//! The manager runs the counterexamples of a judge itself (DESIGN.md §8.3): each a test file
//! that a model wrote. As with a worker's tests, it goes only into the disposable copy of a
//! check, never into a Git tree. What it shows is told, and changes no verdict.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use orch_store::read;
use orch_store::{Connection, StoreError, write, write::kv_set};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::cancel::cancelled;
use super::checker::Checks;
use super::engine::{Engine, Error, Result, key, required_ids};
use super::execution::file;
use super::handoff;
use super::line_checks;
use super::local::{Local, Problem};
use super::ports::Pump;
use super::premise::left_key;
use super::worker_status::clean_text;
use crate::criteria::{self, DoneCriterion, Expect};
use crate::gitops::Canonical;
use crate::junit::{self, CaseResult, CaseStatus, JunitReport};
use crate::model::Card;
use crate::redact::redact;
use crate::stacks::Stack;

/// How many files of one verdict are run.
pub(super) const MAX: usize = 5;
/// How often each runs on the change (§8.3).
const RUNS: usize = 3;
/// How a file names the words of the goal or the card that ask for what it tests.
const PROMISE: &str = "# promise:";
const ERROR_MAX_CHARS: usize = 300;

/// What the runs of a counterexample show, the strongest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Shows {
    /// It fails every time on the change and passes on main.
    Broke,
    /// It fails every time on the change, and main does not have the code it tests.
    NewCode,
    /// It fails every time on the change, but quotes nothing that asks for what it tests.
    NotPromised,
    /// It fails every time on the change, and does not pass on main either: what a bug that a
    /// change was to mend looks like, and a test that is wrong too.
    FailsOnMain,
    Flips,
    Passes,
    /// No run says whether it passes.
    NotRun,
}

impl Shows {
    pub fn proves(self) -> bool {
        matches!(self, Self::Broke | Self::NewCode)
    }

    fn says(self) -> &'static str {
        match self {
            Self::Broke => {
                "fails in 3 of 3 runs on this change and passes on main. It proves a defect"
            }
            Self::NewCode => {
                "fails in 3 of 3 runs on this change, and main does not have the code it tests. \
                 It proves a defect if what it expects is what the words it quotes ask for"
            }
            Self::NotPromised => {
                "fails in 3 of 3 runs on this change, but quotes no words of the goal or the card \
                 that ask for what it tests. It proves nothing"
            }
            Self::FailsOnMain => {
                "fails in 3 of 3 runs on this change and does not pass on main either. So it does \
                 not show that the change broke something, but the change may not do what the \
                 words it quotes ask for"
            }
            Self::Flips => {
                "fails in some of 3 runs on this change and not in others. It proves nothing"
            }
            Self::Passes => "passes on this change. It proves nothing",
            Self::NotRun => "gave no result. It proves nothing",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Counterexample {
    /// The file as the judge wrote it.
    text: String,
    /// Empty until the manager ran it. Its tests can prove a defect in two ways.
    pub found: Vec<Found>,
}

/// What some tests of a counterexample show.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Found {
    pub shows: Shows,
    /// The names of the tests that this is about.
    pub tests: Vec<String>,
    /// The cases of each of `tests` that this is about, one for each of its parameters.
    cases: Vec<Vec<String>>,
    /// How many more there are than `tests` names.
    pub left_out: usize,
    /// How the first of them failed, or why none ran.
    error: String,
}

impl Found {
    fn new(shows: Shows, cases: &[&CaseResult], error: &str) -> Self {
        let (tests, cases, left_out) = named(cases);
        Self {
            shows,
            tests,
            cases,
            left_out,
            error: clean_text(error).chars().take(ERROR_MAX_CHARS).collect(),
        }
    }

    /// The names and the error are a model's and a test's words.
    fn told(&self) -> String {
        let names = match self.tests.as_slice() {
            [] => String::new(),
            names => format!(" {}", names.join(", ")),
        };
        let mut told = format!("Counterexample{names}: {}.", self.shows.says());
        if !self.error.is_empty() {
            told.push_str(&format!(" {}", self.error));
        }
        told
    }
}

/// A line for each, for the next worker and for the person. Those that have not run have one.
pub(crate) fn told(tests: &[Counterexample]) -> Vec<String> {
    let mut told = Vec::new();
    for test in tests {
        if test.found.is_empty() {
            let not_yet = "Counterexample: has not run to its end. It proves nothing yet.";
            told.push(not_yet.to_owned());
        }
        told.extend(test.found.iter().map(Found::told));
    }
    told.dedup();
    told
}

/// The first of a judge's `repro_tests`, before any of them ran. One with a secret in it is
/// neither kept nor run.
pub(super) fn of_verdict(tests: &[String]) -> Vec<Counterexample> {
    let kept = |text: &String| {
        let mut test = Counterexample {
            text: redact(text),
            found: Vec::new(),
        };
        if test.text != *text {
            let why = "It holds secret-shaped text.";
            test.found = vec![Found::new(Shows::NotRun, &[], why)];
        }
        test
    };
    tests.iter().take(MAX).map(kept).collect()
}

fn verdict_key(verdict: &str) -> String {
    format!("verdict:{verdict}:repros")
}

pub(super) fn save(
    tx: &orch_store::Transaction<'_>,
    verdict: &str,
    tests: &[Counterexample],
    now: f64,
) -> std::result::Result<(), StoreError> {
    kv_set(tx, &verdict_key(verdict), &json!(tests), now)
}

/// The counterexamples that came with a verdict, with what they showed.
pub(crate) fn load(
    conn: &Connection,
    verdict: &str,
) -> std::result::Result<Vec<Counterexample>, StoreError> {
    let saved = read::kv_get(conn, &verdict_key(verdict))?.unwrap_or_default();
    Ok(serde_json::from_value(saved).unwrap_or_default())
}

/// The verdicts of a card, oldest first.
fn verdicts(conn: &Connection, card: &str) -> std::result::Result<Vec<String>, StoreError> {
    let mut stmt = conn.prepare("SELECT id FROM verdicts WHERE card_id = ? ORDER BY rowid")?;
    let ids = stmt.query_map([card], |r| r.get(0))?;
    Ok(ids.collect::<std::result::Result<_, _>>()?)
}

/// Whether `text` quotes at least two whole words in a row of `sources`, what the judge was
/// given to judge the change by.
fn promised(text: &str, sources: &str) -> bool {
    let words = |text: &str| {
        let text = clean_text(text).to_lowercase();
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let sources = words(sources);
    text.lines()
        .filter_map(|line| line.trim().strip_prefix(PROMISE))
        .map(|quote| words(quote.trim().trim_matches(['"', '\''])))
        .any(|quote| {
            let whole = format!(r"(?:^|\W){}(?:\W|$)", regex::escape(&quote));
            quote.contains(' ') && Regex::new(&whole).is_ok_and(|r| r.is_match(&sources))
        })
}

/// The code that a failure says is not there.
fn missing(text: &str) -> Option<String> {
    // An object of no class of the product is what the code returned, not code.
    static ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?:module|type object) '[^'\n]+' has no attribute '[^'\n]+'",
            r"|'[A-Z][^'\n]*' object has no attribute '[^'\n]+'",
        ))
        .expect("missing attribute pattern")
    });
    if let Some((module, name)) = junit::import_error(text) {
        return Some(format!("{module} {name}"));
    }
    let found = ATTRIBUTE.find(text)?.as_str();
    (!found.starts_with("'NoneType'")).then(|| found.to_owned())
}

/// What a file shows by its `runs` on the change, and on main when it fails in all of them, with
/// the cases of its tests that show it.
fn classify<'a, E>(
    runs: &'a [JunitReport],
    on_main: impl FnOnce() -> std::result::Result<JunitReport, E>,
) -> std::result::Result<BTreeMap<Shows, Vec<&'a CaseResult>>, E> {
    let fails = |c: &CaseResult| c.status == CaseStatus::Failed && !c.xpass_strict;
    let mut failed: BTreeMap<&str, Vec<&CaseResult>> = BTreeMap::new();
    for case in runs.iter().flat_map(|r| &r.cases).filter(|c| fails(c)) {
        failed.entry(&case.id).or_default().push(case);
    }
    let first = |of: Vec<Vec<&'a CaseResult>>| of.into_iter().map(|cases| cases[0]).collect();
    let (always, at_times): (Vec<_>, Vec<_>) = failed
        .into_values()
        .partition(|cases| cases.len() == runs.len());
    if always.is_empty() {
        if !at_times.is_empty() {
            return Ok([(Shows::Flips, first(at_times))].into());
        }
        let ends: Vec<_> = runs.iter().map(JunitReport::by_id).collect();
        let passes = |c: &&CaseResult| {
            let mut ends = ends.iter().map(|run| run.get(c.id.as_str()));
            ends.all(|end| end.is_some_and(|c| c.status == CaseStatus::Passed))
        };
        let first = runs.first().into_iter().flat_map(|run| &run.cases);
        let passed: Vec<_> = first.filter(passes).collect();
        let shows = if passed.is_empty() {
            Shows::NotRun
        } else {
            Shows::Passes
        };
        return Ok([(shows, passed)].into());
    }
    let main = on_main()?;
    let there = main.by_id();
    let of = |case: &CaseResult| {
        let now = missing(&case.message);
        let absent = match there.get(case.id.as_str()) {
            Some(c) if c.status == CaseStatus::Passed => return Shows::Broke,
            Some(c) => missing(&c.message),
            None => (main.collection_missing.first()).map(|(_, m, name)| format!("{m} {name}")),
        };
        // Without a package of its own the test never comes to the code.
        if absent.is_some() && absent != now && junit::import_error(&case.message).is_none() {
            Shows::NewCode
        } else {
            Shows::FailsOnMain
        }
    };
    let always: Vec<_> = first(always);
    let mut found: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for case in always {
        found.entry(of(case)).or_default().push(case);
    }
    if found.keys().any(|shows| shows.proves()) {
        found.retain(|shows, _| shows.proves());
    }
    // A test that is there in both ways comes first in both, so that [`named`] keeps all of its
    // cases or none.
    let mut ways: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for (shows, case) in found
        .iter()
        .flat_map(|(s, cases)| cases.iter().map(move |c| (s, c)))
    {
        ways.entry(test(case)).or_default().insert(*shows);
    }
    for cases in found.values_mut() {
        cases.sort_by_key(|case| ways[test(case)].len() == 1);
    }
    Ok(found)
}

/// Why a file gave no result, by the first of its runs that says so.
fn why_not_run(runs: &[JunitReport]) -> String {
    if let Some((_, module, name)) = runs.iter().find_map(|r| r.collection_missing.first()) {
        return match name.as_str() {
            "" => format!("It needs {module}, which is not here."),
            name => format!("It needs {name} of {module}, which is not here."),
        };
    }
    let mut cases = runs.iter().flat_map(|r| &r.cases);
    match cases.find(|c| !c.message.is_empty()) {
        Some(case) => case.message.clone(),
        None if runs.iter().all(|r| r.collection_errors.is_empty()) => "It holds no test.".into(),
        None => "It could not be loaded.".into(),
    }
}

/// Where and by what the files run.
struct Runner<'a> {
    local: Local,
    git: &'a Canonical,
    /// The folder of the card's own tests, so that a file sees the same settings and helpers.
    folder: String,
}

impl<'a> Runner<'a> {
    /// `None` for a card whose tests pytest does not run.
    fn of(checks: &Checks<'_>, git: &'a Canonical, card: &Card, cards: &[Card]) -> Option<Self> {
        let commands = card.spec.done_criteria.iter().chain(&checks.full_test);
        commands
            .into_iter()
            .find(|c| Stack::of(&c.runner) == Some(Stack::Pytest))?;
        let ids = required_ids(card, cards);
        let folder = ids.first().and_then(|id| file(id).rsplit_once('/'));
        Some(Self {
            local: checks.local.clone()?,
            git,
            folder: folder.map_or_else(String::new, |(folder, _)| format!("{folder}/")),
        })
    }

    /// What ends its runs once it is set.
    fn over(&mut self) -> Arc<AtomicBool> {
        Arc::clone(self.local.over.insert(Default::default()))
    }

    fn run(
        &self,
        tree: &str,
        text: &str,
        by: Instant,
    ) -> std::result::Result<JunitReport, Problem> {
        let hash = crate::hex::encode(&Sha256::digest(text)[..6]);
        let path = format!("{}test_orch_repro_{hash}.py", self.folder);
        let alone = DoneCriterion {
            runner: junit::PYTEST.into(),
            argv: vec!["pytest".into(), format!("./{path}")],
            expect: Expect {
                tests_min: 1,
                failed: 0,
                skipped: 0,
            },
        };
        let mut local = self.local.clone();
        local.by = Some(by);
        let run = local.run_with(self.git, tree, &alone, false, Some((&path, text)))?;
        Ok(run.report)
    }

    /// The runs on the change, as many as there are to be.
    fn on_change(
        &self,
        tree: &str,
        text: &str,
        by: Instant,
    ) -> std::result::Result<Vec<JunitReport>, Problem> {
        if !line_checks::scan(
            "test_orch_repro.py",
            &text.lines().map(str::to_owned).collect::<Vec<_>>(),
            None,
            &[],
            &[],
            &[],
            &[],
        )
        .is_empty()
        {
            return Err(Problem::Invalid);
        }
        (0..RUNS).map(|_| self.run(tree, text, by)).collect()
    }

    /// Run each of `tests` that has not run. All of them together get the time that one run of
    /// a check gets. A stop leaves the rest as they are.
    fn all(
        &self,
        (from, tree): (&str, &str),
        mut tests: Vec<Counterexample>,
        sources: &str,
    ) -> Vec<Counterexample> {
        let next = self.shares(tests.len());
        for test in tests.iter_mut().filter(|t| t.found.is_empty()) {
            let by = next();
            let runs = self.on_change(tree, &test.text, by);
            let promised = promised(&test.text, sources);
            let result = runs.and_then(|runs| {
                let shown = classify(&runs, || self.run(from, &test.text, by))?;
                let found = shown.into_iter().map(|(shows, cases)| {
                    let error = match shows {
                        Shows::NotRun => why_not_run(&runs),
                        _ => cases[0].message.clone(),
                    };
                    let fails = shows.proves() || shows == Shows::FailsOnMain;
                    let shows = if fails && !promised {
                        Shows::NotPromised
                    } else {
                        shows
                    };
                    Found::new(shows, &cases, &error)
                });
                Ok(found.collect())
            });
            if self.local.interrupted() {
                break;
            }
            test.found = result
                .unwrap_or_else(|problem| vec![Found::new(Shows::NotRun, &[], no_result(problem))]);
        }
        tests
    }

    /// When the next of `tests` files has to be over, with all that its runs need before they
    /// start: after its share of the time that all of them have, and with that time at the
    /// latest.
    fn shares(&self, tests: usize) -> impl Fn() -> Instant {
        let all = self.local.timeout;
        let share = all / u32::try_from(tests.max(1)).unwrap_or(u32::MAX);
        let end = Instant::now() + all;
        move || end.min(Instant::now() + share)
    }
}

/// The counterexamples that proved a defect of an earlier change of a card.
pub(super) struct Earlier<'a> {
    runner: Runner<'a>,
    tests: Vec<Counterexample>,
}

impl Earlier<'_> {
    /// What each of their tests says of the change `tree`, in lines of its check summary for the
    /// judge. No verdict rests on it: the test may be about something this change no longer has.
    /// A stop leaves out the rest.
    fn on(&self, tree: &str) -> String {
        let next = self.runner.shares(self.tests.len());
        let mut told = String::new();
        for test in &self.tests {
            let runs = self.runner.on_change(tree, &test.text, next());
            if self.runner.local.interrupted() {
                break;
            }
            let runs = runs.unwrap_or_default();
            for (says, names) in again(&test.found, &runs) {
                let names = names.join(", ");
                told.push_str(&format!(
                    "\n- Counterexample of an earlier review: {names} {says}."
                ));
            }
        }
        told
    }
}

/// What `runs` on a later change say of the tests that `found` names, those of which they say the
/// same together. Only the cases it is about count. Of a test whose cases prove a defect in two
/// ways the worst is told, so it passes when all of them do.
fn again<'a>(found: &'a [Found], runs: &[JunitReport]) -> Vec<(&'static str, Vec<&'a str>)> {
    let mut ends: Vec<(&str, _)> = Vec::new();
    for found in found {
        for (name, cases) in found.tests.iter().zip(&found.cases) {
            let mut own = runs.to_vec();
            for run in &mut own {
                run.cases.retain(|c| cases.contains(&case(c)));
            }
            let shown = classify(&own, || Err(()));
            let shown = shown.map(|shown| shown.into_iter().next());
            // The worst first.
            let end = match shown {
                Err(()) if found.shows == Shows::NewCode => (
                    1,
                    "still fails in 3 of 3 runs on this change. Main did not have the code it \
                     tests, so the test itself may be wrong",
                ),
                Err(()) => (0, "still fails in 3 of 3 runs on this change"),
                Ok(Some((Shows::Flips, _))) => (2, "fails in some of 3 runs on this change"),
                Ok(Some((Shows::Passes, passed))) if passed.len() == cases.len() => {
                    (4, "passes on this change")
                }
                Ok(_) => (3, "gave no result on this change"),
            };
            match ends.iter_mut().find(|(known, _)| known == name) {
                Some((_, worst)) => *worst = end.min(*worst),
                None => ends.push((name, end)),
            }
        }
    }
    let mut told: Vec<(_, Vec<_>)> = Vec::new();
    for (name, (_, says)) in ends {
        match told.iter_mut().find(|(said, _)| *said == says) {
            Some((_, names)) => names.push(name),
            None => told.push((says, vec![name])),
        }
    }
    told
}

/// The name of a test without its file, which another run may name from another folder.
fn in_file(id: &str) -> &str {
    id.split_once("::").map_or(id, |(_, name)| name)
}

/// The name of the test of a case, without its file and parameters.
fn test(c: &CaseResult) -> &str {
    in_file(criteria::strip_params(&c.id))
}

/// What tells a case from the others of its file: its parameters may hold a secret.
fn case(c: &CaseResult) -> String {
    crate::hex::encode(&Sha256::digest(in_file(&c.id))[..8])
}

/// The names of the first of these tests, without their file and parameters, the cases of each,
/// and how many more tests there are.
fn named(cases: &[&CaseResult]) -> (Vec<String>, Vec<Vec<String>>, usize) {
    let (mut names, mut of): (Vec<String>, Vec<Vec<String>>) = Default::default();
    for c in cases {
        let name = test(c);
        if names.last().is_none_or(|last| last != name) {
            names.push(name.to_owned());
            of.push(Vec::new());
        }
        of.last_mut().expect("just pushed").push(case(c));
    }
    let left_out = names.len().saturating_sub(handoff::NAMES_MAX);
    names.truncate(handoff::NAMES_MAX);
    of.truncate(handoff::NAMES_MAX);
    (handoff::names(&names), of, left_out)
}

fn no_result(problem: Problem) -> &'static str {
    match problem {
        Problem::Invalid => "The checks refuse its text.",
        Problem::TimedOut => {
            "It did not end within its time. The test or the code it calls may hang."
        }
        Problem::Failed | Problem::Killed(_) => {
            "The run ended without a report. The code it calls may have ended the process."
        }
        Problem::Infra | Problem::NoRunner => "The local checks could not run it.",
    }
}

/// `last_verdict.counterexamples` of a handoff.
pub(super) fn for_worker(tests: &[Counterexample]) -> Value {
    json!(told(tests))
}

/// Ends the runs once the card is gone: a person skipped it, or cancelled its goal.
struct UntilGone<'a, 'p> {
    pump: &'a mut (dyn Pump + 'p),
    card: &'a str,
    over: &'a AtomicBool,
}

impl Pump for UntilGone<'_, '_> {
    fn begin(&mut self, conn: &mut Connection) {
        self.pump.begin(conn);
    }

    fn serve(&mut self, conn: &mut Connection, wait: Duration) {
        self.pump.serve(conn, wait);
        // What cannot be read now is read again in a moment.
        let card = read::get_card(conn, self.card).ok().flatten();
        // A card that is checked stays as it is until the step after (§27.5).
        let gone = |c: read::CardRow| {
            c.state == "cancelled" || cancelled(conn, &c.goal_id).unwrap_or_default()
        };
        if card.is_some_and(gone) {
            self.over.store(true, Ordering::Relaxed);
        }
    }
}

/// What the judge of `card` is given to judge a change by.
pub(super) fn sources(goal: &str, card: &Card) -> String {
    format!("{goal}\n{}\n{}", card.spec.title, card.spec.instructions)
}

impl<'e> Engine<'e> {
    /// The last counterexamples that proved a defect of `c`, as far as the goal and the card
    /// still ask for what they test.
    pub(super) fn earlier_counterexamples(
        &self,
        c: &Card,
        cards: &[Card],
        checks: &Checks<'_>,
    ) -> Result<Option<Earlier<'e>>> {
        let mut tests = Vec::new();
        for verdict in verdicts(self.conn, &c.id)? {
            tests.extend(load(self.conn, &verdict)?);
        }
        for test in &mut tests {
            test.found.retain(|found| found.shows.proves());
        }
        tests.retain(|t| !t.found.is_empty());
        if tests.is_empty() {
            return Ok(None);
        }
        let goal = read::get_goal(self.conn, &c.goal_id)?.ok_or(Error::Invalid("missing goal"))?;
        let asked = sources(&super::planning::goal_brief(self.conn, &goal, &c.id)?, c);
        let mut seen = HashSet::new();
        tests.reverse();
        tests.retain(|t| promised(&t.text, &asked) && seen.insert(t.text.clone()));
        tests.truncate(MAX);
        let runner = Runner::of(checks, self.git, c, cards).filter(|_| !tests.is_empty());
        Ok(runner.map(|runner| Earlier { runner, tests }))
    }

    /// See [`Earlier::on`].
    pub(super) fn run_again(&mut self, c: &Card, mut earlier: Earlier<'e>, tree: &str) -> String {
        let over = earlier.runner.over();
        self.until_gone(&c.id, &over, || earlier.on(tree))
    }

    /// Do `work` aside, and set `over` once the card is gone.
    fn until_gone<T: Send>(
        &mut self,
        card: &str,
        over: &AtomicBool,
        work: impl FnOnce() -> T + Send,
    ) -> T {
        let mut pump = (self.pump.as_deref_mut()).map(|pump| UntilGone { pump, card, over });
        let pump = pump.as_mut().map(|pump| pump as &mut dyn Pump);
        super::ports::aside(pump, self.conn, work)
    }

    /// Run the counterexamples of `verdict`, which is saved, on the change `trees` that it
    /// judged, and tell the next worker and the person what they show.
    pub(super) fn run_counterexamples(
        &mut self,
        c: &Card,
        attempt: &str,
        trees: (&str, &str),
        verdict: &str,
        mut tests: Vec<Counterexample>,
        sources: &str,
    ) -> Result<()> {
        let Some(checks) = self.local.filter(|checks| checks.local.is_some()) else {
            return Ok(());
        };
        if let Some(mut runner) = Runner::of(checks, self.git, c, &self.cards()?) {
            let over = runner.over();
            let turn = checks.underway.judge(&c.id);
            tests = self.until_gone(&c.id, &over, || runner.all(trees, tests, sources));
            drop(turn);
        } else {
            for test in &mut tests {
                let why = "The tests of this card do not run with pytest.";
                test.found = vec![Found::new(Shows::NotRun, &[], why)];
            }
        }
        let now = self.now();
        write(self.conn, |tx| {
            save(tx, verdict, &tests, now)?;
            // The card's handoff, and the one its failure keeps. A person who took the card over
            // meanwhile left another one, without a verdict.
            for key in [key(c, "handoff"), left_key(attempt)] {
                if let Some(mut left) = read::kv_get(tx, &key)?
                    && left["last_verdict"].is_object()
                {
                    left["last_verdict"]["counterexamples"] = for_worker(&tests);
                    kv_set(tx, &key, &left, now)?;
                }
            }
            Ok(())
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitops::{CollectOpts, Git, GitOptions};

    /// The report of a run of one test, which ends with `end`: a word for a pass, a skip or a
    /// setup error, and anything else as the message of its failure.
    fn ran(end: &str) -> JunitReport {
        let case = match end {
            "passes" => String::new(),
            "skips" => "<skipped message=\"not here\"/>".into(),
            "setup" => "<error message=\"no such fixture\"/>".into(),
            message => format!("<failure message=\"{message}\"/>"),
        };
        let xml = match end.strip_prefix("load: ") {
            Some(why) => format!(
                "<testcase classname=\"\" name=\"test_a\"><error message=\"collection \
                 failure\">{why}</error></testcase>"
            ),
            None => format!("<testcase classname=\"test_a\" name=\"test_it\">{case}</testcase>"),
        };
        let xml = format!("<testsuites><testsuite name=\"pytest\">{xml}</testsuite></testsuites>");
        junit::parse_junit(xml.as_bytes(), Some(junit::PYTEST), junit::MAX_JUNIT_BYTES).unwrap()
    }

    #[test]
    fn only_what_fails_every_time_and_not_on_main_proves_a_defect() {
        let wrong = "assert 1 == 2";
        let no_name = "ImportError: cannot import name 'sub' from 'calc'";
        let no_module = "ModuleNotFoundError: No module named 'calc'";
        let no_attribute = "AttributeError: module 'calc' has no attribute 'sub'";
        let no_method = "AttributeError: 'Calc' object has no attribute 'sub'";
        let none = "AttributeError: 'NoneType' object has no attribute 'sub'";
        let load = |why: &str| format!("load: {why}");
        for (runs, main, shows) in [
            ([wrong; 3], "passes", Shows::Broke),
            // Main has no code for it: the file does not load, or the test itself says so.
            ([wrong; 3], &load(no_module), Shows::NewCode),
            ([wrong; 3], &load(no_name), Shows::NewCode),
            ([wrong; 3], no_name, Shows::NewCode),
            ([wrong; 3], no_attribute, Shows::NewCode),
            ([wrong; 3], no_method, Shows::NewCode),
            // What the code of main returned is not code that it lacks.
            ([wrong; 3], none, Shows::FailsOnMain),
            ([wrong; 3], "assert 0 == 2", Shows::FailsOnMain),
            ([wrong; 3], "setup", Shows::FailsOnMain),
            // The same is missing with the change, or a package that neither has.
            ([no_attribute; 3], no_attribute, Shows::FailsOnMain),
            (
                ["No module named 'numpy'"; 3],
                &load(no_name),
                Shows::FailsOnMain,
            ),
            ([wrong, "passes", wrong], "passes", Shows::Flips),
            (["passes"; 3], "passes", Shows::Passes),
            (["skips"; 3], "passes", Shows::NotRun),
            (["setup"; 3], "passes", Shows::NotRun),
            // One pass is no pass on this change.
            (["passes", "skips", "setup"], "passes", Shows::NotRun),
            ([&load(no_name); 3], "passes", Shows::NotRun),
            (["[XPASS(strict)] it"; 3], "passes", Shows::NotRun),
        ] {
            let reports = runs.map(ran);
            let found = classify(&reports, || Ok::<_, Problem>(ran(main))).unwrap();
            assert_eq!(found.len(), 1, "{runs:?} and {main} on main");
            let (found, cases) = found.first_key_value().unwrap();
            assert_eq!(*found, shows, "{runs:?} and {main} on main");
            assert_eq!(shows != Shows::NotRun, named(cases).0 == ["test_it"]);
        }
    }

    #[test]
    fn a_file_quotes_the_words_that_ask_for_what_it_tests() {
        let asked = "Add up <two> numbers.\nNegative numbers\ncount too.";
        for (line, valid) in [
            ("# promise: negative numbers count too", true),
            ("  # promise: \"up <two> numbers\"", true),
            // Not in the text, too short to say anything, and no quote.
            ("# promise: numbers may be complex", false),
            ("# promise: numbers", false),
            // Two words, but cut out of others.
            ("# promise: d up", false),
            ("# promise: negative number", false),
            ("# promise:", false),
            ("# negative numbers count too", false),
        ] {
            let text = format!("import calc\n{line}\n");
            assert_eq!(promised(&text, asked), valid, "{line}");
        }
    }

    /// §6.4: a secret that is cut no longer looks like one, so it is masked first.
    #[test]
    fn a_failure_message_is_masked_before_it_is_cut() {
        let part = "a1B2c3D4e5".repeat(30);
        let token = format!("eyJ{part}.eyJ{part}.{part}");
        let message = format!("{} {token}", "x".repeat(ERROR_MAX_CHARS - 50));
        let runs = [&message; RUNS].map(|m| ran(m));
        let found = classify(&runs, || Ok::<_, Problem>(ran("passes"))).unwrap();
        let cases = &found[&Shows::Broke];
        let kept = Found::new(Shows::Broke, cases, &cases[0].message);
        for text in [
            kept.told(),
            json!(kept).to_string(),
            cases[0].message.clone(),
        ] {
            assert!(text.contains("xxx") && !text.contains("eyJ"), "{text}");
        }
    }

    #[test]
    fn a_secret_is_neither_kept_nor_run() {
        let secret = format!("ghp_{}", "a1B2c3D4e5".repeat(4));
        let [kept] = &of_verdict(&[format!("KEY = '{secret}'")])[..] else {
            panic!("one counterexample");
        };
        assert!(!json!(kept).to_string().contains(&secret));
        assert_eq!(kept.found[0].shows, Shows::NotRun);
    }

    /// The report of a run of these tests of one file, each with its end as [`ran`] takes it.
    fn ran_all(tests: &[(&str, &str)]) -> JunitReport {
        let mut report = ran("passes");
        report.cases = (tests.iter())
            .map(|(name, end)| CaseResult {
                id: format!("test_a.py::{name}"),
                ..ran(end).cases.remove(0)
            })
            .collect();
        report
    }

    /// `test_it[add]` broke and `test_it[sub]` tests new code. One line tells how both end now,
    /// however many tests of new code come before it in the file.
    #[test]
    fn a_test_that_proved_a_defect_in_two_ways_is_told_once_by_its_worst_case() {
        let (wrong, absent) = (
            "assert 1 == 2",
            "AttributeError: module 'calc' has no attribute 'sub'",
        );
        let still = "still fails in 3 of 3 runs on this change";
        for before in [0, handoff::NAMES_MAX - 1, handoff::NAMES_MAX] {
            let others: Vec<_> = (0..before).map(|n| format!("test_a{n:02}")).collect();
            let run = |ends: [&str; 2], other| {
                let mut tests: Vec<_> = others.iter().map(|name| (name.as_str(), other)).collect();
                tests.extend([("test_it[add]", ends[0]), ("test_it[sub]", ends[1])]);
                ran_all(&tests)
            };
            let failed = [(); RUNS].map(|()| run([wrong; 2], wrong));
            let main = || Ok::<_, Problem>(run(["passes", absent], absent));
            let shown = classify(&failed, main).unwrap();
            let found: Vec<_> = (shown.iter())
                .map(|(shows, cases)| Found::new(*shows, cases, ""))
                .collect();
            assert_eq!(found.len(), 2);
            assert!(found.iter().all(|f| f.tests.len() <= handoff::NAMES_MAX));
            let says = |runs: [JunitReport; RUNS]| {
                let told = again(&found, &runs).into_iter();
                let told: Vec<_> = told
                    .filter(|(_, names)| names.contains(&"test_it"))
                    .collect();
                assert_eq!(told.len(), 1, "{before}: {told:?}");
                told[0].0
            };
            for (ends, end) in [
                (["passes", "passes"], "passes on this change"),
                (["passes", "skips"], "gave no result on this change"),
                (["skips", wrong], still),
                (["passes", wrong], still),
                ([wrong, "passes"], still),
            ] {
                let told = says([(); RUNS].map(|()| run(ends, "passes")));
                assert!(told.starts_with(end), "{before}, {ends:?}: {told}");
            }
            let flips = [["passes"; 2], ["passes", wrong], ["passes"; 2]];
            let told = says(flips.map(|ends| run(ends, "passes")));
            assert_eq!(told, "fails in some of 3 runs on this change", "{before}");
        }
    }

    #[test]
    fn the_tests_a_file_has_too_many_of_to_name_are_counted() {
        let names: Vec<_> = (0..handoff::NAMES_MAX + 2)
            .map(|n| format!("test_{n}"))
            .collect();
        let all: Vec<_> = names.iter().map(|n| (&**n, "assert 1 == 2")).collect();
        let all = ran_all(&all).cases;
        let kept = Found::new(Shows::Broke, &all.iter().collect::<Vec<_>>(), "");
        assert_eq!(kept.tests.len(), handoff::NAMES_MAX);
        assert_eq!(json!(kept)["left_out"], 2);
    }

    fn repository(at: &std::path::Path) -> Canonical {
        let repo = at.join("repo.git");
        let git = Git::new(&at.join("gitconfig"), GitOptions::default()).unwrap();
        let init = ["init", "--bare", "-q", repo.to_str().unwrap()];
        git.run(&init, &Default::default()).unwrap();
        Canonical::new(git, &repo)
    }

    /// All files together have the time of one check, and what a run needs before it starts
    /// takes from it. Here that is slow: each step of it is ended, by a stop too, and no test starts
    /// after it.
    #[test]
    fn a_preparation_that_takes_all_the_time_leaves_none_for_the_next_run() {
        let Some(here) = super::super::local::test_local() else {
            return;
        };
        // The Python that uv makes answers only whether it has pytest.
        let python = "[ \"$2\" = -B ] && exec /bin/sleep 60; exit 0";
        for (slow, cancelled) in [
            ("--version", false),
            ("--version", true),
            ("sync", false),
            ("probe", false),
            ("probe", true),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let started = temp.path().join("started");
            let uv = format!(
                "#!/bin/sh\n[ \"$1\" = {slow} ] && exec /bin/sleep 60\n\
                 [ \"$1\" = --version ] && {{ echo uv 1; exit; }}\n\
                 [ {slow} = probe ] || {{ echo uv >> {started:?}; exit 1; }}\n\
                 bin=$UV_PROJECT_ENVIRONMENT/bin; /bin/mkdir -p $bin\n\
                 echo '#!/bin/sh\n{python}' > $bin/python; /bin/chmod +x $bin/python\n"
            );
            crate::test_program::install(&temp.path().join("uv"), &uv);
            let git = repository(temp.path());
            let project = tempfile::tempdir().unwrap();
            std::fs::write(project.path().join("uv.lock"), "").unwrap();
            let tree = git.collect_tree(project.path(), &CollectOpts::default());
            let tree = tree.unwrap();
            let tools = crate::stacks::Tools::new(temp.path().into());
            let state = crate::state::StatePaths::new(temp.path().join("state"));
            let mut local = here.clone().with_tools(tools).with_stop(&state);
            local.timeout = Duration::from_secs(if cancelled { 600 } else { 2 });
            let over = Arc::clone(local.over.insert(Default::default()));
            let runner = Runner {
                local,
                git: &git,
                folder: String::new(),
            };
            let test =
                |n: u32| format!("def test_{n}():\n    open({started:?}, 'a').write('{n}')\n");
            let before = Instant::now();
            let ran = std::thread::scope(|s| {
                s.spawn(|| {
                    std::thread::sleep(Duration::from_secs(2));
                    over.store(cancelled, Ordering::Relaxed);
                });
                runner.all((&tree, &tree), of_verdict(&[test(1), test(2)]), "")
            });
            assert!(before.elapsed() < Duration::from_secs(30), "{slow}");
            assert_eq!(std::fs::read_to_string(&started).unwrap_or_default(), "");
            // What a stop ended has not run.
            let shows: Vec<_> = ran.iter().flat_map(|t| &t.found).map(|f| f.shows).collect();
            let none = if cancelled { 0 } else { 2 };
            assert_eq!(shows, vec![Shows::NotRun; none], "{slow}");
        }
    }

    #[test]
    fn real_files_run_beside_the_tests_of_the_card_and_leave_nothing_in_git() {
        let Some(here) = super::super::local::test_local() else {
            return;
        };
        let mut local = here.clone();
        let temp = tempfile::tempdir().unwrap();
        let git = repository(temp.path());
        let tree = |add: &str, waits: &str| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("tests")).unwrap();
            let fixture = "import pytest\n\n@pytest.fixture\ndef two():\n    return 2\n";
            std::fs::write(dir.path().join("tests/conftest.py"), fixture).unwrap();
            let code = format!(
                "def add(a, b):\n    return {add}\n\ndef end():\n    while {waits}:\n        pass\n"
            );
            std::fs::write(dir.path().join("calc.py"), code).unwrap();
            git.collect_tree(dir.path(), &CollectOpts::default())
                .unwrap()
        };
        let (main, change) = (tree("a + b", "False"), tree("a - b", "True"));
        let objects = || {
            let all = ["cat-file", "--batch-all-objects", "--batch-check"];
            git.run(&all, Default::default()).unwrap().stdout
        };
        let before = objects();
        local.timeout = Duration::from_secs(30);
        let mut runner = Runner {
            local,
            git: &git,
            folder: "tests/".into(),
        };
        let test = |body: &str| {
            format!("# promise: add numbers\nfrom calc import add\n\ndef test_it({body}\n")
        };
        let files = [
            test("):\n    while True:\n        pass"),
            test("):\n    import os\n    os._exit(3)"),
            test("two):\n    assert add(two, 2) == 4"),
            "def broken(:\n".to_owned(),
            test("):\n    assert add(2, 2) == 5"),
        ];
        // The first takes all of its share, and the second still has its own.
        let mut ran = runner.all((&main, &change), of_verdict(&files[..2]), "Add numbers");
        // The others end by themselves, on a slow machine too.
        runner.local.timeout = Duration::from_secs(600);
        ran.extend(runner.all((&main, &change), of_verdict(&files[2..]), "Add numbers"));
        let ran: Vec<_> = ran.iter().map(|t| &t.found[0]).collect();
        let shows: Vec<_> = ran.iter().map(|found| found.shows).collect();
        let (none, broke, on_main) = (Shows::NotRun, Shows::Broke, Shows::FailsOnMain);
        assert_eq!(shows, [none, none, broke, none, on_main], "{ran:?}");
        assert_eq!(ran[2].tests, ["test_it"]);
        assert!(ran[2].error.contains("assert 0 == 4"), "{}", ran[2].error);
        // They ran, and what they call may be what is wrong.
        for (test, why) in [
            (ran[0], "It did not end within its time"),
            (ran[1], "The run ended without a report"),
        ] {
            let told = test.told();
            assert!(
                told.contains("gave no result") && told.contains(why),
                "{told}"
            );
            assert!(!told.contains("did not run"), "{told}");
        }
        assert_eq!(ran[3].error, "It could not be loaded.");
        // A change that hangs is shown by a test that ends by itself.
        let hangs = "):\n    import subprocess, sys\n    end = 'import calc; calc.end()'\n    \
                     subprocess.run([sys.executable, '-c', end], timeout=3, check=True)";
        let own_idea = files[4].replace("add numbers", "my own idea");
        let ran = runner.all(
            (&main, &change),
            of_verdict(&[test(hangs), own_idea]),
            "Add numbers",
        );
        assert_eq!(ran[0].found[0].shows, Shows::Broke, "{:?}", ran[0]);
        assert_eq!(ran[1].found[0].shows, Shows::NotPromised, "{:?}", ran[1]);
        assert_eq!(objects(), before);
    }
}
