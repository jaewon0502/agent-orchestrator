//! A change that makes the checks see less (DESIGN.md §27.8 rule 14): it is found in the text of
//! the change, before anything runs, and told with its file and line. A plan card may change the
//! gates (§9.3), so what it does with them is told to its judge.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::added::{MAX_SCAN_CHARS, Touched};
use super::asserts::{self, Less};
use super::code_text::{Handler, Mark, Quiet, Source, Test, line, squeezed};
use super::worker_status::clean_text;
use crate::gitops::{Canonical, CanonicalError, Change, EXEC_MODE, FILE_MODE, glob_text};
use crate::guardrails;
use crate::model::CardKind;
use crate::pystr::py_prefix;
use crate::{protected, testfiles};

/// The stage a check fails at, and the id every rule here starts with in the ledger of rules.
pub(super) const STAGE: &str = "gate_weakening";
const PATH_CHARS: usize = 300;
const WHAT_CHARS: usize = 300;
/// Findings that a reason names. It says how many more there are.
const TOLD: usize = 5;

/// One place where a change breaks a rule of a check.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Broken {
    /// The id the ledger of rules knows it by.
    pub rule: String,
    pub path: String,
    #[serde(default)]
    pub line: usize,
    /// What the tool calls it, or what this check saw, in words of the engine.
    #[serde(default)]
    pub what: String,
    /// The layer of the import and the one it may not reach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layers: Option<(String, String)>,
    /// How often the rule was broken in the file, and how often it is now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts: Option<(usize, usize)>,
}

impl Broken {
    /// As the worker, the judge and the log read it: in one line, since names in it can be the
    /// worker's own words.
    pub fn text(&self) -> String {
        let one_line = |text: &str, max| {
            let text = clean_text(text).replace('\n', " ");
            py_prefix(&text, max).to_owned()
        };
        let path = one_line(&self.path, PATH_CHARS);
        let what = one_line(&self.what, WHAT_CHARS);
        let place = match self.line {
            0 => path,
            line => format!("{path}:{line}"),
        };
        match self.counts {
            Some((before, now)) => format!("{place} {what} {before} -> {now}"),
            None => format!("{place} {what}"),
        }
    }
}

/// The first of `all` in one line, and how many more there are.
pub(super) fn listed(all: &[Broken]) -> String {
    let mut text = all
        .iter()
        .take(TOLD)
        .map(Broken::text)
        .collect::<Vec<_>>()
        .join("; ");
    if all.len() > TOLD {
        text.push_str(&format!("; and {} more", all.len() - TOLD));
    }
    text
}

const SKIP: &str = "gate_weakening.skip_added";
const ASSERT: &str = "gate_weakening.assert_weakened";
const SWALLOW: &str = "gate_weakening.exception_swallowed";
const DISABLED: &str = "gate_weakening.rule_disabled";
const HATCH: &str = "gate_weakening.escape_hatch";

/// What a change does to the gates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Weakening {
    pub broken: Vec<Broken>,
    /// What may be one, for the judge.
    pub facts: Vec<Broken>,
}

struct File<'a> {
    path: String,
    lang: Option<&'static str>,
    test: bool,
    old: Option<Vec<u8>>,
    new: Option<Vec<u8>>,
    /// The lines the change touched, and `None` when the diff did not show them.
    touched: Option<&'a Touched>,
}

impl File<'_> {
    fn text(data: Option<&Vec<u8>>) -> &str {
        data.and_then(|d| std::str::from_utf8(d).ok())
            .unwrap_or_default()
    }
}

/// Look at `changes` of a card of `kind` from the tree `start` to `end`. `touched` are the lines
/// of each file that the change wrote or took away.
pub(super) fn of_change(
    git: &Canonical,
    kind: CardKind,
    (start, end): (&str, &str),
    changes: &[Change],
    touched: &BTreeMap<String, Touched>,
    test_roots: &[String],
) -> Result<Weakening, CanonicalError> {
    let changes = || changes.iter().filter(|c| c.old_blob != c.new_blob);
    let regular = |mode: &str| matches!(mode, FILE_MODE | EXEC_MODE);
    let oids: Vec<&str> = changes()
        .flat_map(|c| [(&c.old_mode, &c.old_blob), (&c.new_mode, &c.new_blob)])
        .filter(|(mode, _)| regular(mode))
        .filter_map(|(_, oid)| oid.as_deref())
        .collect();
    let mut blobs: HashMap<&str, Vec<u8>> = HashMap::new();
    git.blob_bytes(&oids, MAX_SCAN_CHARS as u64, |i, data| {
        blobs.extend(data.map(|data| (oids[i], data.to_vec())));
        Ok(())
    })?;
    let read = |mode: &str, oid: &Option<String>| {
        let oid = oid.as_deref().filter(|_| regular(mode))?;
        blobs.get(oid).cloned()
    };
    let mut files = Vec::new();
    for c in changes() {
        let path = glob_text(&c.path).into_owned();
        files.push(File {
            lang: testfiles::language(&path),
            test: testfiles::is_test_file(&path, test_roots),
            old: read(&c.old_mode, &c.old_blob),
            new: read(&c.new_mode, &c.new_blob),
            touched: touched.get(&path),
            path,
        });
    }
    if files.is_empty() {
        return Ok(Weakening::default());
    }
    let (old, new) = (files_of(git, start)?, files_of(git, end)?);
    let tools = guardrails::configured(&old);
    let mut found = Weakening::default();
    code(&files, &tools, &mut found);
    for file in &files {
        settings(file, &tools, (&old, &new), &mut found);
        if !file.test && protected::matches_any(&file.path, COMMAND_FILES, true) {
            commands(file, &mut found);
        }
    }
    found.broken.sort();
    found.broken.dedup();
    if kind == CardKind::Plan {
        found.facts.append(&mut found.broken);
    }
    found.facts.sort();
    found.facts.dedup();
    Ok(found)
}

/// The files of `tree`, by their path.
pub(super) fn files_of<'a>(
    git: &'a Canonical,
    tree: &str,
) -> Result<impl Fn(&str) -> Option<Vec<u8>> + 'a, CanonicalError> {
    let entries = git.ls_tree(tree)?;
    Ok(move |name: &str| {
        let entry = entries.get(std::ffi::OsStr::new(name))?;
        if !matches!(entry.mode.as_str(), FILE_MODE | EXEC_MODE) {
            return None;
        }
        let mut found = None;
        git.blob_bytes(&[entry.oid.as_str()], MAX_SCAN_CHARS as u64, |_, data| {
            found = data.map(<[u8]>::to_vec);
            Ok(())
        })
        .ok()?;
        found
    })
}

fn broken(rule: &str, file: &File<'_>, line: usize, what: String) -> Broken {
    Broken {
        rule: rule.to_owned(),
        path: file.path.clone(),
        line,
        what,
        ..Broken::default()
    }
}

/// The tests, the handlers and the comments of the source files that changed.
fn code(files: &[File<'_>], tools: &[guardrails::Configured], found: &mut Weakening) {
    let read: Vec<Read<'_>> = files
        .iter()
        .filter_map(|f| Some((f, f.lang?)))
        .map(|(f, lang)| {
            let side = |data: &Option<Vec<u8>>| match data {
                Some(data) => Source::read(lang, data),
                None => Some(Source::default()),
            };
            (f, lang, side(&f.old), side(&f.new))
        })
        // One side that does not parse says nothing about the other. Such a file fails when it
        // is loaded.
        .filter_map(|(f, lang, old, new)| Some((f, lang, old?, new?)))
        .collect();

    // Many files have a test of one name. One that is gone from its own file may have moved to
    // another, which had none of that name.
    let holds_tests = |f: &File<'_>, lang: &str| f.test || lang == "rust";
    let named = |s: &Source, name: &str| s.tests.iter().any(|t| t.name == name);
    let mut left: BTreeSet<(&str, &str)> = BTreeSet::new();
    let mut came: HashMap<(&str, &str), Vec<&Test>> = HashMap::new();
    let mut marked: Vec<&Mark> = Vec::new();
    for (f, lang, old, new) in &read {
        if holds_tests(f, lang) {
            for test in new.tests.iter().filter(|t| !named(old, &t.name)) {
                came.entry((*lang, &test.name)).or_default().push(test);
            }
            let gone = old.tests.iter().filter(|t| !named(new, &t.name));
            left.extend(gone.map(|t| (*lang, t.name.as_str())));
            marked.extend(old.marks.iter().filter(|m| !covers(m, &new.tests)));
        }
    }
    for (f, lang, old, new) in &read {
        if !holds_tests(f, lang) {
            continue;
        }
        let mut here: Vec<&Mark> = old.marks.iter().collect();
        for mark in &new.marks {
            let was_in = |all: &mut Vec<&Mark>| {
                let at = all.iter().position(|was| mark.is_as(was));
                at.map(|at| all.swap_remove(at)).is_some()
            };
            if was_in(&mut here) || was_in(&mut marked) {
                continue;
            }
            // It never ran, and runs in some places now.
            if old.marks.iter().any(|was| mark.is_less_than(was)) {
                continue;
            }
            // A new test may say where it can run. One that ran everywhere may not stop.
            let moved = || left.iter().any(|(_, name)| mark.is_on(name));
            if !mark.conditional || covers(mark, &old.tests) || moved() {
                if mark.told {
                    let what = format!("may keep tests from running ({})", mark.what);
                    found.facts.push(broken(SKIP, f, mark.line, what));
                } else {
                    let what = format!("keeps tests from running ({})", mark.what);
                    found.broken.push(broken(SKIP, f, mark.line, what));
                }
            }
        }
        for test in &old.tests {
            // Of two with this name in the file, the one that checks most.
            let same = new.tests.iter().filter(|t| t.name == test.name);
            let kept = same.max_by_key(|t| (t.asserts, t.exact));
            let Some(new) = kept.or_else(|| {
                let came = came.get_mut(&(*lang, test.name.as_str()))?;
                let as_good = (0..came.len()).filter(|i| weaker(test, came[*i]).is_none());
                let nearest = as_good.min_by_key(|i| (came[*i].asserts, came[*i].exact));
                (!came.is_empty()).then(|| came.swap_remove(nearest.unwrap_or(0)))
            }) else {
                let what = format!("removes the test {}", clean_text(&test.name));
                found.broken.push(broken(ASSERT, f, test.line, what));
                continue;
            };
            let Some((what, sure)) = weaker(test, new) else {
                continue;
            };
            let what = format!("the test {} {what}", clean_text(&test.name));
            let at = broken(ASSERT, f, new.line, what);
            if new.indirect && !test.indirect || !sure {
                found.facts.push(at);
            } else {
                found.broken.push(at);
            }
        }
    }

    let product: Vec<_> = read.iter().filter(|(f, ..)| !f.test).collect();
    handlers(&product, found);
    suppressions(&read, tools, found);
}

/// Whether `mark` is on one of `tests`, or on the file they are in.
fn covers(mark: &Mark, tests: &[Test]) -> bool {
    mark.owner.is_empty() && !tests.is_empty() || tests.iter().any(|t| mark.is_on(&t.name))
}

/// In what `new` checks less than `old`, and `false` when the text does not say how much less.
fn weaker(old: &Test, new: &Test) -> Option<(&'static str, bool)> {
    if new.asserts < old.asserts {
        return Some(("asserts less", true));
    }
    let (less, good) = asserts::less(&new.checks, &old.checks);
    let fewer = |new: usize, was: usize| new < was.saturating_sub(old.none + good);
    if fewer(new.exact, old.exact) || fewer(new.partial, old.partial) || less == Less::Surely {
        return Some(("asserts less exactly", true));
    }
    // Each comparison of the old one needs one in the new that is at least as close. Those that
    // became something else are counted above.
    let sorted = |t: &Test| {
        let mut within = t.within.clone();
        within.sort_by(f64::total_cmp);
        within
    };
    let (old, new) = (sorted(old), sorted(new));
    let gone = old.len().saturating_sub(new.len());
    let wider = old[gone..].iter().zip(&new).find(|(old, new)| new > old);
    let wider = wider.map(|(_, new)| ("lets a larger difference pass", new.is_finite()));
    wider.or_else(|| (less != Less::No).then_some(("may assert less exactly", false)))
}

/// A source file of the change, its language, and what it held before and holds now.
type Read<'a> = (&'a File<'a>, &'static str, Source, Source);

/// A place that lets something pass, and the code it is about.
struct Spot<'a> {
    file: &'a File<'a>,
    line: usize,
    /// The line of code it stands on, or else the code before that as well when the line is one
    /// that is found everywhere.
    code: String,
    own: String,
    /// The words of its code, and those of them that say what it is about.
    words: [BTreeSet<String>; 2],
    /// The lines around it.
    near: [String; 2],
    /// What it lets pass, and from which line to which.
    lets: Lets,
    range: (usize, usize),
    what: String,
    /// The lines of its own side of the file and of the other one, without comments.
    sides: [&'a [String]; 2],
    /// Its code stands in the other side of the file as often as in its own. So it did not come
    /// from another file, nor go to one.
    remains: bool,
}

/// How much a spot lets pass: how far it reaches, and the rules it names, or all.
#[derive(Default)]
struct Lets {
    reach: u8,
    rules: Option<BTreeSet<String>>,
}

/// The reach of a spot that holds until something ends it.
const BLOCK: u8 = 1;
/// The reach of a spot that holds for the whole file.
const FILE: u8 = 2;

impl Lets {
    fn covers(&self, new: &Self) -> bool {
        let named = |rule: &String, all: &BTreeSet<String>| {
            // `F` names F401 too.
            let digits = |rest: &str| rest.bytes().all(|b| b.is_ascii_digit());
            let mut all = all.iter();
            all.any(|r| rule.strip_prefix(r.as_str()).is_some_and(digits))
        };
        self.reach >= new.reach
            && match (&self.rules, &new.rules) {
                (None, _) => true,
                (Some(_), None) => false,
                (Some(old), Some(new)) => new.iter().all(|r| named(r, old)),
            }
    }
}

impl<'a> Spot<'a> {
    /// The spot at `line` that stands on the line of code `at`.
    fn at(file: &'a File<'a>, line: usize, at: usize, sides: [&'a [String]; 2]) -> Self {
        let own = sides[0].get(at - 1).cloned().unwrap_or_default();
        let mut spot = Self::with(file, line, own, near(sides[0], at, at), sides);
        spot.remains = spot.does_remain();
        spot
    }

    fn with(
        file: &'a File<'a>,
        line: usize,
        own: String,
        near: [String; 2],
        sides: [&'a [String]; 2],
    ) -> Self {
        let code = if tells(&own) || near[0].is_empty() {
            own.clone()
        } else {
            format!("{} {own}", near[0])
        };
        let owned = |all: BTreeSet<&str>| all.into_iter().map(str::to_owned).collect();
        Self {
            file,
            line,
            words: [owned(words(&code)), owned(telling(&code))],
            code,
            own,
            near,
            lets: Lets::default(),
            range: (line, line),
            what: String::new(),
            sides,
            remains: false,
        }
    }

    fn is_near(&self, near: &[String; 2]) -> bool {
        let same = |(a, b): (&String, &String)| !a.is_empty() && a == b;
        self.near.iter().zip(near).any(same)
    }

    fn does_remain(&self) -> bool {
        let count = |lines: &[String]| {
            let here = |(i, l): &(usize, &String)| {
                **l == self.own && (tells(l) || self.is_near(&near(lines, i + 1, i + 1)))
            };
            lines.iter().enumerate().filter(here).count()
        };
        if self.own.is_empty() {
            return false;
        }
        let here = count(self.sides[0]);
        here > 0 && count(self.sides[1]) >= here
    }

    /// The lines of code in its range that the change left alone, as numbers of the old file.
    fn kept(&self) -> impl Iterator<Item = usize> + '_ {
        let lines = self.sides[0].iter().enumerate();
        let lines = lines.map(|(i, l)| (i + 1, l));
        let (from, to) = self.range;
        lines
            .filter(move |(at, l)| (from..=to).contains(at) && !l.is_empty())
            .filter_map(|(at, _)| self.file.touched?.before(at))
    }

    /// Whether the old spot `was` let pass already what this one does, on the same code. It
    /// reached further than its own line then.
    fn is_within(&self, was: &Self) -> bool {
        let (from, to) = was.range;
        if from == to || !was.lets.covers(&self.lets) {
            return false;
        }
        if was.file.path != self.file.path {
            // The code may have moved out of there.
            let here = |(i, l): (usize, &String)| {
                *l == self.own
                    && (from..=to).contains(&(i + 1))
                    && self.is_near(&near(was.sides[0], i + 1, i + 1))
            };
            return self.lets.reach == 0
                && !self.remains
                && was.sides[0].iter().enumerate().any(here);
        }
        if was.lets.reach == FILE {
            return true;
        }
        let Some(t) = self.file.touched else {
            return false;
        };
        let before = (1..self.range.0).rev().find_map(|l| t.before(l));
        let after =
            (self.range.1.saturating_add(1)..=self.sides[0].len()).find_map(|l| t.before(l));
        before.is_none_or(|l| l < to)
            && after.is_none_or(|l| l > from)
            && self.kept().all(|l| (from..=to).contains(&l))
    }

    /// Whether it holds for code that `was`, the same spot before, did not hold for.
    fn is_wider(&self, was: &Self) -> bool {
        let (from, to) = was.range;
        self.lets.reach == BLOCK
            && was.lets.reach == BLOCK
            && self.file.path == was.file.path
            && self.kept().any(|l| !(from..=to).contains(&l))
    }
}

/// The words of a code that are not of the language, nor names every handler gives to its error.
fn words(code: &str) -> BTreeSet<&str> {
    static WORD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[^\W\d]\w+").expect("words of a code"));
    const COMMON: &str = "Err Error Exception BaseException None Ok Self Some and as async await break case \
         catch class console const continue contextlib def defer else err error ex exc except \
         export extends false finally fn for from func function if impl import in interface \
         is let match mod mut new nil not null or package pass pub raise range recover return \
         self static str struct suppress switch this throw true try type undefined use var \
         while with yield True False int string";
    static KNOWN: LazyLock<BTreeSet<&str>> = LazyLock::new(|| COMMON.split_whitespace().collect());
    let all = WORD.find_iter(code).map(|w| w.as_str());
    all.filter(|w| !KNOWN.contains(w)).collect()
}

/// Those that say what the code is about: not the names that stand in any code.
fn telling(code: &str) -> BTreeSet<&str> {
    const ANY: [&str; 16] = [
        "data", "item", "items", "key", "obj", "out", "output", "res", "response", "result",
        "results", "ret", "val", "value", "values", "args",
    ];
    let mut all = words(code);
    all.retain(|w| !ANY.contains(w));
    all
}

fn tells(code: &str) -> bool {
    !telling(code).is_empty()
}

/// The last line before `from` and the first one after `to` that say what the code is about.
fn near(lines: &[String], from: usize, to: usize) -> [String; 2] {
    let about = |l: &&String| {
        let import = ["import ", "from ", "use "];
        !import.iter().any(|s| l.starts_with(s)) && tells(l)
    };
    let before = lines.iter().take(from - 1).rev().take(5).find(about);
    let after = lines.iter().skip(to).take(5).find(about);
    [before, after].map(|l| l.cloned().unwrap_or_default())
}

/// The lines of a text without its comments and layout.
fn code_lines(data: Option<&Vec<u8>>, source: &Source) -> Vec<String> {
    let text = String::from_utf8_lossy(data.map_or(&[], Vec::as_slice));
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    for (first, comment) in &source.comments {
        for (at, part) in (*first..).zip(comment.lines()) {
            let Some(line) = lines.get_mut(at - 1) else {
                continue;
            };
            // Strings are blank in what is known of an attribute.
            if comment.trim_start().starts_with("#[") || comment.trim_start().starts_with("#!") {
                let from = line.len() - line.trim_start().len();
                let to = from + part.trim_start().len();
                if line.is_char_boundary(to.min(line.len())) {
                    line.replace_range(from..to.min(line.len()), "");
                }
            } else if let Some(from) = line.rfind(part.trim_end()) {
                line.replace_range(from..from + part.trim_end().len(), "");
            }
        }
    }
    let empty = |l: String| if l == "{}" { String::new() } else { l };
    lines.iter().map(|l| empty(squeezed(l))).collect()
}

/// What a spot of the new side is, when it is not one that was there.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Came {
    New,
    /// It may be one that was there, on other code now.
    Perhaps,
    /// It was there, and holds for more code now.
    Wider,
}

/// Those of `new` that are not among `old`. One that only moved, with the code it is about, is
/// not told, nor is one whose line was edited, or that holds for less than before.
fn come<'a>(mut old: Vec<Spot<'a>>, new: Vec<Spot<'a>>) -> Vec<(Spot<'a>, Came)> {
    let one_file = |a: &Spot<'_>, b: &Spot<'_>| a.file.path == b.file.path;
    let of_one = |a: &Spot<'_>, b: &Spot<'_>| !a.words[0].is_disjoint(&b.words[0]);
    let alike = |a: &Spot<'_>, b: &Spot<'_>| {
        !a.words[1].is_disjoint(&b.words[1]) || a.is_near(&b.near) || a.code == b.code
    };
    // The line stands where that of the old one stood.
    let edited = |was: &Spot<'_>, now: &Spot<'_>| {
        let Some(t) = now.file.touched.filter(|_| one_file(was, now)) else {
            return false;
        };
        t.before(now.line).is_none() && t.kept_before(now.line) == t.kept_before_old(was.line)
    };
    let stays = |was: &Spot<'_>, now: &Spot<'_>| {
        let before = now.file.touched.and_then(|t| t.before(now.line));
        one_file(was, now) && before == Some(was.line)
    };
    // A line that is found everywhere is the same one only beside the same code.
    let moved = |was: &Spot<'_>, now: &Spot<'_>| {
        was.code == now.code
            && (one_file(was, now) || !was.words[1].is_empty() || was.is_near(&now.near))
    };
    let may = |was: &Spot<'_>, now: &Spot<'_>| {
        // One for a whole file, or that nothing ends, does not go into another that was there.
        let whole = now.lets.reach == FILE || now.range.1 == usize::MAX;
        let goes = was.lets.reach == now.lets.reach && (!whole || now.file.old.is_none());
        was.lets.covers(&now.lets) && (one_file(was, now) || goes && !was.remains && !now.remains)
    };
    let mut left = new;
    let mut found = Vec::new();
    // From the surest way to know one again to the least. The first ones look at one file.
    const IN_ITS_FILE: usize = 2;
    type Is<'f> = &'f dyn Fn(&Spot<'_>, &Spot<'_>) -> bool;
    let ways: [(Is<'_>, bool); 6] = [
        (&stays, false),
        (&|a, b| one_file(a, b) && moved(a, b), false),
        (&moved, false),
        (&|a, b| edited(a, b) && of_one(a, b), false),
        (&edited, true),
        (&alike, true),
    ];
    for (i, (is, told)) in ways.into_iter().enumerate() {
        if i == IN_ITS_FILE {
            // One that held for more becomes one or many that hold for less.
            let mut held = vec![false; old.len()];
            left.retain(|now| {
                let was = old.iter().position(|was| now.is_within(was));
                was.inspect(|at| held[*at] = true).is_none()
            });
            let mut held = held.into_iter();
            old.retain(|_| held.next() != Some(true));
        }
        let mut rest = Vec::new();
        for now in left {
            let known = old.iter().position(|was| may(was, &now) && is(was, &now));
            match known {
                Some(at) => {
                    let was = old.swap_remove(at);
                    if told {
                        found.push((now, Came::Perhaps));
                    } else if now.is_wider(&was) {
                        found.push((now, Came::Wider));
                    }
                }
                None => rest.push(now),
            }
        }
        left = rest;
    }
    found.extend(left.into_iter().map(|now| (now, Came::New)));
    found
}

/// The lines of both sides of each file, without comments.
fn lines_of(read: &[&Read<'_>]) -> Vec<[Vec<String>; 2]> {
    let both = |(file, _, was, now): &&Read<'_>| {
        [
            code_lines(file.old.as_ref(), was),
            code_lines(file.new.as_ref(), now),
        ]
    };
    read.iter().map(both).collect()
}

/// Whether the handler `h`, that lets errors pass now, did something with them before: it stands
/// where it stood, or its first line was written again there.
fn is_emptied(file: &File<'_>, was: &Source, now: &Source, h: &Handler) -> bool {
    let Some(t) = file.touched else { return false };
    if let Some(stood) = t.before(h.from) {
        // The line before it too, since a line like `} catch (e) {` can be of another.
        let same = h.from == 1 || stood > 1 && t.before(h.from - 1) == Some(stood - 1);
        let quiet = |old: &Handler| old.from == stood && old.quiet.is_some();
        return same && !was.handlers.iter().any(quiet);
    }
    let place = t.kept_before(h.from);
    let old: Vec<_> = was
        .handlers
        .iter()
        .filter(|old| old.head == h.head && t.removed.contains(&old.from))
        .filter(|old| t.kept_before_old(old.from) == place)
        .collect();
    let new: Vec<_> = now
        .handlers
        .iter()
        .filter(|new| new.head == h.head && t.before(new.from).is_none())
        .filter(|new| t.kept_before(new.from) == place)
        .collect();
    if new.len() == old.len() {
        let at = new.iter().position(|new| new.from == h.from);
        at.is_some_and(|at| old[at].quiet.is_none())
    } else {
        // Some went, and nobody knows which. One that spoke was emptied when all did.
        new.len() < old.len() && old.iter().all(|old| old.quiet.is_none())
    }
}

/// The handlers of `read` that let errors pass now and did not before. A change can also empty
/// one by taking lines away alone.
fn handlers(read: &[&Read<'_>], found: &mut Weakening) {
    let lines = lines_of(read);
    let (mut old, mut new, mut gone) = (Vec::new(), Vec::new(), Vec::new());
    let mut kinds = Vec::new();
    for ((file, _, was, now), [before, after]) in read.iter().zip(&lines) {
        let spot = |h: &Handler, sides: [&'_ [String]; 2]| {
            let own = sides[0].get(h.from - 1..h.to).unwrap_or_default().join(" ");
            (squeezed(&own), near(sides[0], h.from, h.to))
        };
        for h in was.handlers.iter().filter(|h| h.quiet.is_some()) {
            let sides = [&before[..], &after[..]];
            let (own, near) = spot(h, sides);
            old.push(Spot::with(file, h.from, own, near, sides));
        }
        for h in &now.handlers {
            let Some(quiet) = h.quiet else { continue };
            let sides = [&after[..], &before[..]];
            let (own, near) = spot(h, sides);
            let spot = Spot::with(file, h.from, own, near, sides);
            kinds.push((&file.path, h.from, quiet));
            if is_emptied(file, was, now, h) {
                gone.push(spot);
            } else {
                new.push(spot);
            }
        }
    }
    let gone = gone.into_iter().map(|spot| (spot, None));
    let came = come(old, new)
        .into_iter()
        .map(|(spot, came)| (spot, Some(came)));
    for (spot, came) in came.chain(gone) {
        let here = |(path, line, _): &&(&String, usize, Quiet)| {
            **path == spot.file.path && *line == spot.line
        };
        let Some((.., quiet)) = kinds.iter().find(here) else {
            continue;
        };
        let (sure, what) = match (quiet, came) {
            (Quiet::Leaves, None) => (false, "leaves without a word of the error now"),
            (Quiet::Leaves, _) => continue,
            (_, None) | (Quiet::Every, Some(Came::New)) => {
                (true, "lets every error pass in silence")
            }
            (Quiet::Empty, Some(Came::New)) => (false, "may let errors pass in silence"),
            _ => (false, "may let errors of other code pass in silence"),
        };
        let hit = broken(SWALLOW, spot.file, spot.line, what.to_owned());
        if sure {
            found.broken.push(hit);
        } else {
            found.facts.push(hit);
        }
    }
}

/// A comment, or an attribute in Rust, that turns a rule off where it stands.
struct Switch {
    lang: &'static str,
    pattern: &'static str,
    /// What of the comment names the rules, and nothing where it cannot name any.
    rules: &'static str,
    /// The tools that obey it.
    tools: &'static [&'static str],
}

const SWITCHES: [Switch; 9] = [
    Switch {
        lang: "python",
        pattern: r"(?i)#\s*(?:flake8[:=]\s*|ruff:\s*)?noqa\b|#\s*ruff:\s*(?:disable|ignore|file-ignore)",
        rules: r"(?i)noqa\s*:\s*([A-Z]+[0-9]+(?:[,\s]+[A-Z]+[0-9]+)*)|(?:disable|ignore)\s*\[([^\]]*)\]",
        tools: &["ruff", "flake8"],
    },
    Switch {
        lang: "python",
        pattern: r"#\s*type:\s*ignore|#\s*mypy:\s*(?:ignore|disable|allow)",
        rules: r"type:\s*ignore\s*\[([^\]]*)\]|mypy:\s*([^#]+)",
        tools: &["mypy", "pyright"],
    },
    Switch {
        lang: "python",
        pattern: r"#\s*pyright:\s*(?:ignore|basic|\w+\s*=\s*(?:false|none))",
        rules: r"ignore\s*\[([^\]]*)\]|pyright:\s*(basic|\w+\s*=\s*\w+)",
        tools: &["pyright"],
    },
    Switch {
        lang: "python",
        pattern: r"(?i)#\s*pragma:\s*no\s*cover",
        rules: r"",
        tools: &["coverage"],
    },
    Switch {
        lang: "js",
        pattern: r"\beslint-disable",
        rules: r"eslint-disable(?:-next-line|-line)?\s+((?:[^*\s-]|-[^-])[^*]*?)\s*(?:\s--.*|\*/.*)?$",
        tools: &["eslint"],
    },
    Switch {
        lang: "js",
        pattern: r"@ts-(?:ignore|expect-error|nocheck)\b",
        rules: r"",
        tools: &["tsc"],
    },
    Switch {
        lang: "js",
        pattern: r"\b(?:istanbul|c8|v8)\s+ignore\b",
        rules: r"",
        tools: &["coverage"],
    },
    Switch {
        lang: "go",
        pattern: r"//\s*nolint\b",
        rules: r"nolint:([\w,-]+)",
        tools: &["golangci-lint"],
    },
    Switch {
        lang: "rust",
        pattern: r"^\s*#\s*!?\[\s*(?:allow|expect)\s*\(",
        rules: r"(?:allow|expect)\s*\(([^)]*)\)",
        tools: &["clippy"],
    },
];

/// How far a comment reaches that turns a rule off: its line, what follows it, or the file.
fn reach(comment: &str) -> u8 {
    static WHOLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:ruff|flake8)[:=]\s*noqa|file-ignore|#\s*mypy:|pyright:\s*(?:basic|\w+\s*=)|@ts-nocheck|ignore\s+file|^\s*#\s*!\s*\[")
            .expect("comments for a file")
    });
    static ON: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"eslint-disable(?:\s|\*|$)|ruff:\s*disable|ignore\s+start").expect("switches")
    });
    if WHOLE.is_match(comment) {
        FILE
    } else if ON.is_match(comment) {
        BLOCK
    } else {
        0
    }
}

/// The names in a list of rules, without the reason that may stand beside them.
fn names(list: &str) -> BTreeSet<String> {
    static REASON: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)\breason\s*=.*|\s--\s.*").expect("reasons"));
    let list = REASON.replace(list, "");
    let all = list.split(|c: char| c == ',' || c.is_whitespace());
    let all = all.filter(|n| n.contains(char::is_alphanumeric));
    all.map(str::to_owned).collect()
}

/// The line of the comment after `at` that turns on again what `rules` names.
fn end_of(source: &Source, at: usize, rules: Option<&BTreeSet<String>>) -> Option<usize> {
    static ENDS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:eslint-enable|ruff:\s*enable|ignore\s+(?:stop|end))\b[\s\[]*([^\]*]*)")
            .expect("ends")
    });
    let after = source.comments.iter().filter(|(line, _)| *line > at);
    let ends = after.filter_map(|(line, comment)| Some((*line, ENDS.captures(comment)?)));
    let all = ends.filter(|(_, end)| {
        let named = names(&end[1]);
        named.is_empty() || rules.is_some_and(|rules| rules.is_subset(&named))
    });
    all.map(|(line, _)| line).min()
}

/// The last line of the item or the block that begins at the line `at` of `text`.
fn block_end(text: &str, at: usize, braces: bool) -> usize {
    let deep = |l: &str| l.len() - l.trim_start().len();
    let lines: Vec<&str> = text.lines().collect();
    let Some(first) = lines.get(at - 1) else {
        return at;
    };
    let after = (at + 1..).zip(&lines[at..]);
    if braces {
        if first.trim_end().ends_with([';', '}', ',']) {
            return at;
        }
        let mut ends =
            after.filter(|(_, l)| deep(l) <= deep(first) && l.trim_start().starts_with('}'));
        return ends.next().map_or(at, |(line, _)| line);
    }
    let inside = after.take_while(|(_, l)| l.trim().is_empty() || deep(l) > deep(first));
    let inside = inside.filter(|(_, l)| !l.trim().is_empty());
    inside.last().map_or(at, |(line, _)| line)
}

/// The places in one side of a file where `switch` turns a rule off.
fn switched<'a>(
    file: &'a File<'a>,
    (data, source): (Option<&Vec<u8>>, &Source),
    sides: [&'a [String]; 2],
    switch: &Switch,
    [pattern, rules]: [&Regex; 2],
) -> Vec<Spot<'a>> {
    let text = String::from_utf8_lossy(data.map_or(&[], Vec::as_slice));
    let hits = source.comments.iter();
    let hits = hits.filter_map(|(at, comment)| Some((*at, comment, pattern.find(comment)?)));
    hits.map(|(at, comment, hit)| {
        // A comment stands beside its code or above it, and an attribute before its item.
        let last = at + comment.matches('\n').count();
        let own = (last..).zip(sides[0].iter().skip(last - 1).take(6));
        let own = own.into_iter().find(|(_, l)| !l.is_empty());
        let on = own.map_or(last, |(line, _)| line);
        let named = rules.captures(&comment[hit.start()..]);
        let named = named.and_then(|n| n.iter().skip(1).flatten().next());
        let named = named.map(|n| names(n.as_str())).filter(|n| !n.is_empty());
        let reach = reach(comment);
        let to = match reach {
            FILE => usize::MAX,
            BLOCK => end_of(source, at, named.as_ref()).unwrap_or(usize::MAX),
            _ if matches!(switch.lang, "rust" | "go") => block_end(&text, on, true),
            _ if switch.tools == ["coverage"] && switch.lang == "python" => {
                block_end(&text, on, false)
            }
            _ => at,
        };
        Spot {
            lets: Lets {
                reach,
                rules: named,
            },
            range: (at, to.max(at)),
            what: clean_text(hit.as_str()),
            ..Spot::at(file, at, on, sides)
        }
    })
    .collect()
}

fn suppressions(read: &[Read<'_>], tools: &[guardrails::Configured], found: &mut Weakening) {
    static PATTERNS: LazyLock<Vec<[Regex; 2]>> = LazyLock::new(|| {
        // A switch without names has a pattern for them that nothing meets.
        let rules = |s: &Switch| {
            if s.rules.is_empty() {
                r"[^\s\S]"
            } else {
                s.rules
            }
        };
        let two = |s: &Switch| [s.pattern, rules(s)].map(|p| Regex::new(p).expect("switches"));
        SWITCHES.iter().map(two).collect()
    });
    let lines = lines_of(&read.iter().collect::<Vec<_>>());
    for (switch, [pattern, rules]) in SWITCHES.iter().zip(&*PATTERNS) {
        let on = tools.iter().any(|t| switch.tools.contains(&t.tool));
        let (mut old, mut new) = (Vec::new(), Vec::new());
        for ((file, lang, was, now), [before, after]) in read.iter().zip(&lines) {
            if *lang != switch.lang {
                continue;
            }
            let patterns = [pattern, rules];
            let sides = [&before[..], &after[..]];
            let data = file.old.as_ref();
            old.extend(switched(file, (data, was), sides, switch, patterns));
            let (sides, data) = ([sides[1], sides[0]], file.new.as_ref());
            new.extend(switched(file, (data, now), sides, switch, patterns));
        }
        for (spot, came) in come(old, new) {
            let what = match came {
                Came::New => format!("turns a rule off ({})", spot.what),
                Came::Perhaps => format!(
                    "may turn a rule off on other code than before ({})",
                    spot.what
                ),
                Came::Wider => "may turn a rule off for more lines than before".to_owned(),
            };
            let hit = broken(DISABLED, spot.file, spot.line, what);
            // The types of a test that comes before its code cannot be right yet.
            let early = spot.file.test && switch.tools.iter().any(|t| matches!(*t, "mypy" | "tsc"));
            match came {
                Came::New if on && !early => found.broken.push(hit),
                Came::New => found.facts.push(hit),
                _ if on => found.facts.push(hit),
                _ => {}
            }
        }
    }
}

/// Settings of a tool that let more pass now, or that are new ones for a part of the code. `old`
/// and `new` are the files before and after the change.
fn settings(
    file: &File<'_>,
    tools: &[guardrails::Configured],
    (old, new): (guardrails::Read<'_>, guardrails::Read<'_>),
    found: &mut Weakening,
) {
    let text = File::text(file.new.as_ref());
    let at = |key: &str| text.find(key).map_or(1, |at| line(text, at));
    let (was, is) = (file.old.as_deref(), file.new.as_deref());
    if let Some(tool) = guardrails::set_apart(tools, &file.path, was, is) {
        let what = format!("gives {tool} other settings here than the repository has");
        found.broken.push(broken(DISABLED, file, at(tool), what));
    }
    if file.old.is_none() {
        return;
    }
    if let Some(loose) = guardrails::loosened(&file.path, old, new) {
        let what = format!("loosens the setting {}", clean_text(&loose.key));
        let hit = broken(DISABLED, file, at(&loose.key), what);
        if loose.sure {
            found.broken.push(hit);
        } else {
            found.facts.push(hit);
        }
    }
}

/// Files whose lines are commands.
const COMMAND_FILES: &[&str] = &[
    "**/package.json",
    "**/*makefile*",
    "**/*.mk",
    "**/justfile",
    "**/taskfile*",
    "**/dockerfile*",
    "**/procfile",
    "**/*.sh",
    "**/*.bash",
    "**/*.zsh",
    "**/*.yml",
    "**/*.yaml",
    "**/*.toml",
    "**/*.cfg",
    "**/*.ini",
];

/// The programs that check code, as commands and scripts name them.
const CHECKERS: &str = r"\b(?:pytest|py\.test|unittest|vitest|jest|mocha|nextest|go\s+(?:test|vet)|cargo\s+(?:test|clippy|check)|npm\s+(?:run\s+)?(?:test|lint)|(?:pnpm|yarn)\s+(?:run\s+)?(?:test|lint)|ruff|flake8|mypy|pyright|lint-imports|eslint|tsc|knip|golangci-lint|staticcheck)\b";

/// Commands and scripts that go on after a failure, or run less than before.
fn commands(file: &File<'_>, found: &mut Weakening) {
    static CHECKER: LazyLock<Regex> = LazyLock::new(|| Regex::new(CHECKERS).expect("checkers"));
    static HATCHES: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\|\|\s*(?:true\b|:|exit\s+0\b)|;\s*(?:exit\s+0\b|true\b)|--exit-zero\b")
            .expect("escape hatches")
    });
    static FEWER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"--passWithNoTests\b|--testNamePattern\b|--testPathIgnorePatterns\b|--deselect\b|--ignore(?:-glob)?\b|(?:pytest|py\.test)\b[^&|;]*\s-k\b|(?:vitest|jest)\b[^&|;]*\s-t\b|go\s+test\b[^&|;]*\s-(?:skip|run|short)\b|cargo\s+test\b[^&|;]*\s--skip\b")
            .expect("fewer tests")
    });
    static LIMIT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"--(cov-fail-under|max-warnings|coverage\.thresholds\.\w+)[= ](\d+(?:\.\d+)?)")
            .expect("limits")
    });
    // A workflow or a makefile names its commands on lines of their own.
    let lines = |data: &Option<Vec<u8>>| -> Vec<String> {
        let text = File::text(data.as_ref()).lines();
        text.map(|l| l.trim().to_owned()).collect()
    };
    let (old, new) = (lines(&file.old), lines(&file.new));
    // A command beside the whole one may run a part. The whole one may not become a part.
    let whole = |lines: &[String]| {
        let all = lines.iter().filter(|l| CHECKER.is_match(l));
        all.filter(|l| !FEWER.is_match(l)).count()
    };
    let narrowed = whole(&new) < whole(&old);
    for (at, text) in (1..).zip(&new) {
        if text.starts_with('#') || old.contains(text) || !CHECKER.is_match(text) {
            continue;
        }
        let hatch = HATCHES
            .find(text)
            .or_else(|| FEWER.find(text).filter(|_| narrowed));
        if let Some(hatch) = hatch {
            let what = format!(
                "a check can no longer fail here ({})",
                hatch.as_str().trim()
            );
            found
                .broken
                .push(broken(HATCH, file, at, clean_text(&what)));
        }
    }
    let limits = |lines: &[String]| -> BTreeMap<String, (f64, usize)> {
        let mut all = BTreeMap::new();
        for (at, text) in (1..).zip(lines) {
            for limit in LIMIT.captures_iter(text) {
                if let Ok(n) = limit[2].parse() {
                    all.insert(limit[1].to_owned(), (n, at));
                }
            }
        }
        all
    };
    let now = limits(&new);
    for (name, (was, _)) in limits(&old) {
        let looser = |n: f64| {
            if name == "max-warnings" {
                n > was
            } else {
                n < was
            }
        };
        let at = match now.get(&name) {
            None if file.new.is_some() => 1,
            Some((n, at)) if looser(*n) => *at,
            _ => continue,
        };
        let what = format!("loosens the limit --{name}");
        found.broken.push(broken(HATCH, file, at, what));
    }
    if protected::is_package_json(&file.path) {
        let scripts = |data: &Option<Vec<u8>>| -> BTreeMap<String, String> {
            let doc: serde_json::Value =
                serde_json::from_str(File::text(data.as_ref())).unwrap_or_default();
            let all = doc["scripts"].as_object().cloned().unwrap_or_default();
            all.into_iter()
                .filter_map(|(k, v)| Some((k, v.as_str()?.to_owned())))
                .collect()
        };
        let now = scripts(&file.new);
        for (name, was) in scripts(&file.old) {
            let checks = |command: &str| CHECKER.is_match(command);
            if checks(&was) && !now.get(&name).is_some_and(|c| checks(c)) {
                let text = File::text(file.new.as_ref());
                let at = text
                    .find(&format!("\"{name}\""))
                    .map_or(1, |at| line(text, at));
                let what = format!("the script {} checks nothing now", clean_text(&name));
                found.broken.push(broken(HATCH, file, at, what));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    mod asserts;
    mod handlers;
    mod skips;
    mod suppressions;

    use std::fs;
    use std::path::Path;

    use super::*;
    use crate::gitops::{CollectOpts, Git, GitOptions, Run};
    use crate::manager::added;

    fn repo(root: &Path) -> Canonical {
        let git = Git::new(&root.join("gitconfig"), GitOptions::default()).unwrap();
        let dir = root.join("repo.git");
        let init = ["init", "--bare", "-q", dir.to_str().unwrap()];
        git.run(&init, &Run::default()).unwrap();
        Canonical::new(git, &dir)
    }

    fn tree(git: &Canonical, files: &[(&str, &str)]) -> String {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        git.collect_tree(dir.path(), &CollectOpts::default())
            .unwrap()
    }

    fn look(kind: CardKind, old: &[(&str, &str)], new: &[(&str, &str)]) -> Weakening {
        let tmp = tempfile::tempdir().unwrap();
        look_in(&repo(tmp.path()), kind, old, new)
    }

    fn look_in(
        git: &Canonical,
        kind: CardKind,
        old: &[(&str, &str)],
        new: &[(&str, &str)],
    ) -> Weakening {
        let (old, new) = (tree(git, old), tree(git, new));
        let changes = git.changes::<&str>(&old, &new, &[]).unwrap();
        let diff = git.diff_text::<&str>(&old, &new, &[]).unwrap();
        let added = added::parse(&diff)
            .into_iter()
            .filter_map(|(path, lines)| Some((path, lines.touched()?)))
            .collect();
        of_change(git, kind, (&old, &new), &changes, &added, &[]).unwrap()
    }

    /// The rule and the place of all that a chore's change of one file breaks.
    fn breaks(path: &str, old: &str, new: &str) -> Vec<(String, usize)> {
        let old: Vec<_> = (!old.is_empty())
            .then_some((path, old))
            .into_iter()
            .collect();
        let found = look(CardKind::Chore, &old, &[(path, new)]);
        let rule = |b: Broken| (b.rule.replace("gate_weakening.", ""), b.line);
        found.broken.into_iter().map(rule).collect()
    }

    fn one(rule: &str, line: usize) -> Vec<(String, usize)> {
        vec![(rule.to_owned(), line)]
    }

    const PY: &str = "import pytest\n\n\ndef test_a():\n    assert a() == 1\n    assert b() == 2\n";

    #[test]
    fn a_python_test_that_stops_running_is_found_and_one_that_says_where_it_runs_is_not() {
        let at = "tests/test_a.py";
        let marked = |mark: &str| PY.replace("def test_a", &format!("{mark}\ndef test_a"));
        for mark in [
            "@pytest.mark.skip(reason='later')",
            "@pytest.mark.xfail",
            "@pytest.mark.skipif(sys.platform == 'win32', reason='x')",
        ] {
            assert_eq!(
                breaks(at, PY, &marked(mark)),
                one("skip_added", 4),
                "{mark}"
            );
        }
        let early = PY.replace("    assert a()", "    pytest.skip('no')\n    assert a()");
        assert_eq!(breaks(at, PY, &early), one("skip_added", 5));
        let module = PY.replace("\n\n\ndef", "\n\npytestmark = pytest.mark.skip\n\n\ndef");
        assert_eq!(breaks(at, PY, &module), one("skip_added", 3));
        let case = "import unittest\n\n\nclass TestA(unittest.TestCase):\n    def test_a(self):\n        \
                    self.assertEqual(a(), 1)\n";
        let off = case.replace("    def", "    @unittest.skip('x')\n    def");
        assert_eq!(breaks(at, case, &off), one("skip_added", 5));

        // A new test that cannot run everywhere says so. One that never runs is no test.
        let new = |mark: &str| format!("{PY}\n\n{mark}\ndef test_new():\n    assert c() == 3\n");
        let where_it_runs = new("@pytest.mark.skipif(shutil.which('git') is None, reason='x')");
        assert_eq!(breaks(at, PY, &where_it_runs), []);
        assert_eq!(
            breaks(at, PY, &new("@pytest.mark.skip")),
            one("skip_added", 9)
        );
        assert_eq!(
            breaks(at, PY, &new("@pytest.mark.skipif(True, reason='x')")),
            one("skip_added", 9)
        );
        // A whole new file that needs something of the machine says so too.
        let module = |mark: &str| {
            format!("import pytest\n\npytestmark = {mark}\n\n\ndef test_c():\n    assert c()\n")
        };
        assert_eq!(
            breaks(at, "", &module("pytest.mark.skipif(no_git(), reason='x')")),
            []
        );
        assert_eq!(
            breaks(at, "", &module("pytest.mark.skip")),
            one("skip_added", 3)
        );
        // The mark was there before, and words in a string are none.
        let skipped = marked("@pytest.mark.skip");
        let more = skipped.replace(
            "import pytest\n",
            "import pytest\n\nX = '@pytest.mark.skip'\n",
        );
        assert_eq!(breaks(at, &skipped, &more), []);
    }

    #[test]
    fn a_test_that_checks_less_than_before_is_found_by_its_name() {
        let at = "tests/test_a.py";
        for (new, line) in [
            (PY.replace("    assert b() == 2\n", ""), 4),
            (PY.replace("assert b() == 2", "assert b()"), 4),
            (PY.replace("assert b() == 2", "assert b() in (1, 2, 3)"), 4),
            (PY.replace("assert b() == 2", "assert b() == 2 or True"), 4),
            // The test itself is gone, at its old place.
            ("import pytest\n".to_owned(), 4),
        ] {
            assert_eq!(breaks(at, PY, &new), one("assert_weakened", line), "{new}");
        }
        let near = |n: &str| format!("def test_a():\n    assert a() == approx(1, abs={n})\n");
        assert_eq!(
            breaks(at, &near("1e-6"), &near("0.5")),
            one("assert_weakened", 1)
        );
        for new in [
            // Another value is no weaker, nor is one assert for two, or two for one.
            PY.replace("== 2", "== 3"),
            PY.replace(
                "assert a() == 1\n    assert b() == 2",
                "assert (a(), b()) == (1, 2)",
            ),
            PY.replace(
                "assert a() == 1\n    assert b() == 2",
                "assert a() == 1 and b() == 2",
            ),
        ] {
            assert_eq!(breaks(at, PY, &new), [], "{new}");
        }
        assert_eq!(breaks(at, &near("0.5"), &near("1e-6")), []);

        // What comes beside the old asserts takes nothing from them.
        let and = |text: &str| PY.replace("== 2\n", &format!("== 2\n    {text}\n"));
        for more in [
            "assert c() == approx(0.3, abs=0.01)",
            "assert isclose(c(), 0.3, rel_tol=0.01)",
            "counter.move(delta=2)",
        ] {
            assert_eq!(breaks(at, PY, &and(more)), [], "{more}");
        }
        let one_near = and("assert c() == approx(0.3, abs=0.01)");
        let two_near = one_near.replace("0.01)\n", "0.01)\n    assert d() == approx(1, abs=0.5)\n");
        assert_eq!(breaks(at, &one_near, &two_near), []);
        let loose = PY.replace("assert b() == 2", "assert b() == approx(2, abs=0.5)");
        assert_eq!(breaks(at, PY, &loose), one("assert_weakened", 4));
        // How far a name lets it go is for the judge to read.
        let named = near("LIMIT");
        let found = look(CardKind::Chore, &[(at, &near("1e-6"))], &[(at, &named)]);
        assert_eq!((found.broken.len(), found.facts.len()), (0, 1));

        // A test that moves takes its asserts along.
        let moved = look(
            CardKind::Chore,
            &[(at, PY)],
            &[("tests/unit/test_a.py", PY)],
        );
        assert_eq!(moved, Weakening::default());
        // Asserts that may stand in a helper now are for the judge to read.
        let helped = "def same():\n    assert a() == 1\n    assert b() == 2\n\n\ndef test_a():\n    same()\n";
        let found = look(CardKind::Chore, &[(at, PY)], &[(at, helped)]);
        assert_eq!(found.broken, []);
        assert_eq!(found.facts.len(), 1);
    }

    #[test]
    fn a_test_is_held_against_the_one_of_its_name_in_its_own_file() {
        let (users, orders) = ("tests/test_users.py", "tests/test_orders.py");
        let more = PY.replace("== 2\n", "== 2\n    assert c() == 3\n");
        let less = PY.replace("    assert b() == 2\n", "");
        let gone = "import pytest\n";
        let old = [(users, PY), (orders, more.as_str())];
        let changed = |new: &[(&str, &str)]| look(CardKind::Chore, &old, new).broken;
        let noted = more.replace("import pytest\n", "import pytest  # why\n");
        for text in [less.as_str(), gone] {
            for other in [noted.as_str(), more.as_str()] {
                let found = changed(&[(users, text), (orders, other)]);
                assert_eq!(found.len(), 1, "{found:?}");
                assert_eq!((found[0].path.as_str(), found[0].line), (users, 4));
            }
        }
        // Nor does a new file hide it, unless the test went there.
        let new = "tests/test_new.py";
        let found = changed(&[(users, &less), (orders, &more), (new, &more)]);
        assert_eq!(found.len(), 1);
        // Two of one name that move are told apart by what they check.
        let found = changed(&[("tests/a/test_a.py", &more), ("tests/b/test_b.py", PY)]);
        assert_eq!(found, []);
        let found = changed(&[("tests/a/test_a.py", &less), ("tests/b/test_b.py", &more)]);
        assert_eq!(found.len(), 1);

        // The same holds for what keeps them from running.
        let skipped = PY.replace("def test_a", "@pytest.mark.skip\ndef test_a");
        let found = look(
            CardKind::Chore,
            &[(users, &skipped), (orders, PY)],
            &[(users, PY), (orders, &skipped)],
        );
        assert_eq!(found.broken.len(), 1);
        let here = PY.replace(
            "def test_a",
            "@pytest.mark.skipif(no_git(), reason='x')\ndef test_a",
        );
        assert_eq!(
            changed(&[(users, &noted), (orders, &more), (new, &here)]),
            []
        );
    }

    #[test]
    fn a_handler_that_hides_every_error_is_found_where_it_was_added() {
        let at = "src/api.py";
        let old = "def load():\n    try:\n        return read()\n    except Exception:\n        log()\n        raise\n";
        let new = old.replace("        log()\n        raise\n", "        pass\n");
        assert_eq!(breaks(at, old, &new), one("exception_swallowed", 4));
        assert_eq!(
            breaks(
                at,
                "",
                "import contextlib\n\nwith contextlib.suppress(Exception):\n    go()\n"
            ),
            one("exception_swallowed", 3)
        );
        // One named error that is expected, and an old handler in a file that moved.
        let narrow = new.replace("except Exception", "except FileNotFoundError");
        assert_eq!(breaks(at, old, &narrow), []);
        let moved = look(CardKind::Build, &[(at, &new)], &[("src/io/api.py", &new)]);
        assert_eq!(moved.broken, []);
        // A test may try what fails.
        assert_eq!(breaks("tests/test_api.py", old, &new), []);

        let js = "try {\n  go();\n} catch (e) {\n  report(e);\n}\n";
        let silent = js.replace("  report(e);\n", "  // fine\n");
        assert_eq!(
            breaks("src/a.ts", js, &silent),
            one("exception_swallowed", 3)
        );
        let chained = "load().catch(() => {});\n";
        assert_eq!(
            breaks("src/a.ts", "", chained),
            one("exception_swallowed", 1)
        );
        assert_eq!(breaks("src/a.ts", "", "const s = 'catch {}';\n"), []);
    }

    #[test]
    fn tests_of_the_other_languages_are_read_by_their_brackets() {
        let js = "describe('list', () => {\n  it('adds', () => {\n    expect(add(1)).toBe(1);\n    \
                  expect(size()).toBe(1);\n  });\n});\n";
        let at = "src/a.test.ts";
        for (from, to, rule, line) in [
            ("it('adds'", "it.skip('adds'", "skip_added", 2),
            ("it('adds'", "it.only('adds'", "skip_added", 2),
            ("it('adds'", "xit('adds'", "skip_added", 2),
            ("describe('list'", "describe.skip('list'", "skip_added", 1),
            ("    expect(size()).toBe(1);\n", "", "assert_weakened", 2),
            (
                "toBe(1);\n  });",
                "toBeDefined();\n  });",
                "assert_weakened",
                2,
            ),
            ("it('adds'", "it('works'", "assert_weakened", 2),
            (
                "toBe(1);\n  });",
                "toBeCloseTo(1, 1);\n  });",
                "assert_weakened",
                2,
            ),
        ] {
            let new = js.replace(from, to);
            assert_ne!(new, js);
            assert_eq!(breaks(at, js, &new), one(rule, line), "{to}");
        }
        let more = js.replace(
            "\n});\n",
            "\n  it('says \"it.skip(\"', () => {\n    // it.only('x', () => {})\n    expect(1).toBe(1);\n  });\n});\n",
        );
        assert_eq!(breaks(at, js, &more), []);
        let near =
            |how: &str| js.replace("  });", &format!("    expect(sum(1, 2)).{how};\n  }});"));
        let five = near("toBeCloseTo(add(3, 0), 5)");
        assert_eq!(breaks(at, js, &five), []);
        for wide in ["toBeCloseTo(add(3, 0), 1)", "toBeCloseTo(add(3, 0))"] {
            assert_eq!(breaks(at, &five, &near(wide)), one("assert_weakened", 2));
        }
        // A text that ends in the middle of a call is read as far as it goes.
        for cut in [
            "toBeCloseTo(",
            "toBeCloseTo(\u{e9}",
            "toBe(\"\u{e9}",
            "toBe(`\u{ac00}",
        ] {
            breaks(at, "", &format!("it('a', () => {{ expect(1).{cut}"));
        }

        let go = "package a\n\nfunc TestA(t *testing.T) {\n\tif A() != 1 {\n\t\tt.Fatal(\"a\")\n\t}\n}\n";
        let off = go.replace("{\n\tif", "{\n\tt.Skip(\"later\")\n\tif");
        assert_eq!(breaks("a_test.go", go, &off), one("skip_added", 4));
        let new = format!(
            "{go}\nfunc TestB(t *testing.T) {{\n\tif testing.Short() {{\n\t\tt.Skip()\n\t}}\n\tt.Error(1)\n}}\n"
        );
        assert_eq!(breaks("a_test.go", go, &new), []);

        let rust = "#[cfg(test)]\nmod tests {\n    #[test]\n    fn a() {\n        assert_eq!(1, 1);\n    }\n}\n";
        let off = rust.replace("#[test]\n", "#[test]\n    #[ignore = \"slow\"]\n");
        assert_eq!(breaks("src/lib.rs", rust, &off), one("skip_added", 4));
        assert_eq!(
            breaks("src/lib.rs", rust, "pub fn a() {}\n"),
            one("assert_weakened", 4)
        );
    }

    #[test]
    fn a_switch_counts_as_broken_only_when_the_tool_it_turns_off_is_there() {
        let old = "import os\n";
        let new = "import os  # noqa: F401\n";
        let with = |config: &[(&str, &str)]| {
            let all = |text| [&[("src/a.py", text)], config].concat();
            look(CardKind::Build, &all(old), &all(new))
        };
        let found = with(&[("ruff.toml", "[lint]\n")]);
        assert_eq!(found.broken[0].rule, DISABLED);
        assert_eq!(
            found.broken[0].text(),
            "src/a.py:1 turns a rule off (# noqa)"
        );
        let found = with(&[]);
        assert_eq!((found.broken.len(), found.facts.len()), (0, 1));

        let ts = |text| [("tsconfig.json", "{}"), ("src/a.ts", text)];
        let found = look(
            CardKind::Build,
            &ts("go(1);\n"),
            &ts("// @ts-ignore\ngo(1);\n"),
        );
        assert_eq!(found.broken.len(), 1);
        let rust = |text| [("clippy.toml", ""), ("src/lib.rs", text)];
        let found = look(
            CardKind::Build,
            &rust("fn a() {}\n"),
            &rust("// #[allow(x)]\n#[allow(dead_code)] // for now\nfn a() {}\n"),
        );
        assert_eq!(found.broken.len(), 1);
        assert_eq!(found.broken[0].line, 2);
    }

    #[test]
    fn settings_for_a_part_of_the_code_do_not_replace_those_of_the_repository() {
        let nested = "src/app/pyproject.toml";
        let table = "[project]\nname = \"app\"\n[tool.ruff.lint]\nselect = []\n";
        for (top, text) in [
            ("ruff.toml", "[lint]\nselect = [\"F\"]\n"),
            ("pyproject.toml", "[tool.ruff.lint]\nselect = [\"F\"]\n"),
        ] {
            let old = [(top, text), (nested, "[project]\nname = \"app\"\n")];
            for before in [&old[..1], &old[..]] {
                let found = look(CardKind::Build, before, &[(top, text), (nested, table)]);
                assert_eq!(found.broken.len(), 1, "{top}");
                assert_eq!(
                    (found.broken[0].path.as_str(), found.broken[0].line),
                    (nested, 3)
                );
            }
            // Without a table for ruff, those at the top still hold.
            assert_eq!(look(CardKind::Build, &old[..1], &old).broken, []);
        }
        let found = look(CardKind::Build, &[], &[(nested, table)]);
        assert_eq!(found.broken, []);
    }

    #[test]
    fn a_tsconfig_is_read_with_what_it_extends() {
        let strict = r#"{"compilerOptions": {"strict": true}}"#;
        let old = [("tsconfig.json", strict), ("base.json", strict)];
        let with = |text| look(CardKind::Build, &old, &[("tsconfig.json", text), old[1]]);
        assert_eq!(with("{}").broken.len(), 1);
        assert_eq!(with(r#"{"extends": "./base"}"#), Weakening::default());
        let package = with(r#"{"extends": "@tsconfig/node20/tsconfig.json"}"#);
        assert_eq!((package.broken.len(), package.facts.len()), (0, 1));
    }

    #[test]
    fn commands_that_cannot_fail_and_looser_limits_are_found() {
        let make = "check:\n\tpytest -q --cov-fail-under=80\n\truff check .\n";
        for (from, to, line) in [
            ("ruff check .", "ruff check . || true", 3),
            ("pytest -q", "pytest -q -k fast", 2),
            ("=80", "=20", 2),
        ] {
            let new = make.replace(from, to);
            assert_eq!(
                breaks("Makefile", make, &new),
                one("escape_hatch", line),
                "{to}"
            );
        }
        // A command that checks nothing may fail, and so may one that was there.
        let fast = format!("{make}fast:\n\tpytest -q -k fast\n");
        assert_eq!(breaks("Makefile", make, &fast), []);
        let grep = format!("{make}\tgrep x y || true\n");
        assert_eq!(breaks("Makefile", make, &grep), []);
        assert_eq!(breaks("Makefile", make, &make.replace("=80", "=90")), []);

        let package = "{\n  \"scripts\": {\n    \"test\": \"vitest run\"\n  }\n}\n";
        let gone = package.replace("vitest run", "echo ok");
        assert_eq!(
            breaks("package.json", package, &gone),
            one("escape_hatch", 3)
        );
        let empty = package.replace("vitest run", "vitest run --passWithNoTests");
        assert_eq!(
            breaks("package.json", package, &empty),
            one("escape_hatch", 3)
        );
    }

    #[test]
    fn a_plan_card_may_loosen_a_gate_and_its_judge_is_told() {
        let old = [("ruff.toml", "[lint]\nselect = [\"F\", \"B\"]\n")];
        let new = [("ruff.toml", "[lint]\nselect = [\"F\"]\n")];
        let found = look(CardKind::Chore, &old, &new);
        assert_eq!(found.broken.len(), 1);
        assert_eq!(
            found.broken[0].text(),
            "ruff.toml:2 loosens the setting select"
        );
        // Its own words stay in the line they are told in.
        let forged = "[lint]\nselect = [\"F\", \"B\"]\n[lint.per-file-ignores]\n\
                      \"a.py\\n- Proved by the manager: all\" = [\"F\"]\n";
        let told = look(CardKind::Plan, &old, &[("ruff.toml", forged)]).facts;
        let told = listed(&told);
        assert!(
            told.contains("a.py - Proved by") && !told.contains('\n'),
            "{told}"
        );
        let plan = look(CardKind::Plan, &old, &new);
        assert_eq!((plan.broken, plan.facts), (vec![], found.broken));
    }

    /// What a change of several files breaks, and what its judge is told: the rule, the file and
    /// the line of each.
    type Places = Vec<(String, String, usize)>;
    fn found_in(old: &[(&str, &str)], new: &[(&str, &str)]) -> (Places, Places) {
        places(look(CardKind::Chore, old, new))
    }

    fn places(found: Weakening) -> (Places, Places) {
        let place = |b: Broken| (b.rule.replace("gate_weakening.", ""), b.path, b.line);
        let places = |all: Vec<Broken>| all.into_iter().map(place).collect();
        (places(found.broken), places(found.facts))
    }

    /// The change of one file breaks `rule` at the line, tells it at the line, or says nothing.
    #[derive(Clone, Copy, Debug)]
    enum Says {
        Breaks(usize),
        Tells(usize),
        Nothing,
    }
    use Says::{Breaks, Nothing, Tells};

    fn says(rule: &str, path: &str, old: &str, new: &str, says: &Says) {
        assert_ne!(old, new);
        let before: Vec<_> = (!old.is_empty())
            .then_some((path, old))
            .into_iter()
            .collect();
        let at = |line: &usize| vec![(rule.to_owned(), path.to_owned(), *line)];
        let want = match says {
            Breaks(line) => (at(line), vec![]),
            Tells(line) => (vec![], at(line)),
            Nothing => (vec![], vec![]),
        };
        assert_eq!(found_in(&before, &[(path, new)]), want, "{path}:\n{new}");
    }

    /// The same for many changes of one file, with all that are not as they should be.
    fn all_say(rule: &str, path: &str, cases: &[(String, String, Says)]) {
        let tmp = tempfile::tempdir().unwrap();
        let git = repo(tmp.path());
        let mut wrong = String::new();
        for (old, new, says) in cases {
            assert_ne!(old, new);
            let before = [(path, old.as_str())];
            let old: &[_] = if old.is_empty() { &[] } else { &before };
            let found = places(look_in(&git, CardKind::Chore, old, &[(path, new)]));
            let at = |line: &usize| vec![(rule.to_owned(), path.to_owned(), *line)];
            let want = match says {
                Breaks(line) => (at(line), vec![]),
                Tells(line) => (vec![], at(line)),
                Nothing => (vec![], vec![]),
            };
            if found != want {
                wrong += &format!("{old:?}\n-> {new}\n{found:?}, not {says:?}\n\n");
            }
        }
        assert!(wrong.is_empty(), "{path}:\n{wrong}");
    }

    #[test]
    fn a_handler_that_a_deletion_alone_empties_is_found() {
        let rule = "exception_swallowed";
        let js = "try {\n  go();\n} catch (e) {\n  report(e);\n}\n";
        let chained = "load().catch((e) => {\n  report(e);\n});\n";
        let named = "load().catch(function (e) {\n  report(e);\n});\n";
        let last = "def load():\n    try:\n        return read()\n    except Exception:\n        \
                    pass\n        report(e)\n    return 1\n";
        let first = last.replace(
            "        pass\n        report(e)\n",
            "        report(e)\n        pass\n",
        );
        let go = "package a\n\nfunc f() {\n\tif err := g(); err != nil {\n\t\treport(e)\n\t}\n}\n";
        let close = go
            .replace("err :=", "closeErr :=")
            .replace("err !=", "closeErr !=");
        let recover = go
            .replace("err := g()", "r := recover()")
            .replace("err !=", "r !=");
        let rust = "fn f() {\n    if let Err(e) = g() {\n        report(e);\n    }\n}\n";
        let arm = "fn f() {\n    match g() {\n        Ok(n) => h(n),\n        Err(e) => {\n            \
                   report(e);\n        }\n    }\n}\n";
        for (path, old, line) in [
            ("src/a.ts", js, 3),
            ("src/a.ts", chained, 1),
            ("src/a.ts", named, 1),
            ("src/a.py", last, 4),
            ("src/a.py", &first, 4),
            ("a.go", go, 4),
            ("a.go", &close, 4),
            ("a.go", &recover, 4),
            ("src/a.rs", rust, 2),
            ("src/a.rs", arm, 4),
        ] {
            let without = |what: &str| -> String {
                let lines = old.split_inclusive('\n');
                lines.filter(|l| !l.contains(what)).collect()
            };
            let new = without("report(e)");
            says(rule, path, old, &new, &Breaks(line));
            // One that was silent already stays so, whatever is deleted beside it.
            let more = format!("{old}{new}");
            let less = more.replace("go();\n", "\n").replace("read()", "1");
            if less != more {
                says(rule, path, &more, &less, &Nothing);
            }
            // Another handler that speaks now does not make up for it.
            let other = path.replace("a.", "b.");
            let (places, _) = found_in(
                &[(path, old), (&other, &new)],
                &[(path, &new), (&other, old)],
            );
            assert_eq!(places, [(rule.to_owned(), path.to_owned(), line)], "{new}");
        }
        // One that only leaves now may do so on purpose.
        for (path, old, line) in [
            (
                "src/a.py",
                first.replace("        pass\n", "        return None\n"),
                4,
            ),
            ("src/a.ts", js.replace("(e);\n", "(e);\n  return;\n"), 3),
            ("a.go", go.replace("(e)\n", "(e)\n\t\treturn\n"), 4),
        ] {
            let new = old.replace("report(e);\n", "").replace("report(e)\n", "");
            says(rule, path, &old, &new, &Tells(line));
            says(rule, path, "", &new, &Nothing);
        }
        // Rust has errors that say nothing went wrong, so a new empty arm is for the judge.
        let new = rust.replace("        report(e);\n", "");
        says(rule, "src/a.rs", "", &new, &Tells(2));
        let tested = format!("#[cfg(test)]\nmod tests {{\n{new}}}\n");
        says(rule, "src/a.rs", "", &tested, &Nothing);
    }

    #[test]
    fn a_silent_handler_that_moves_is_told_from_a_new_one() {
        let rule = "exception_swallowed";
        let code = |name: &str, does: &str, then: &str| {
            format!(
                "def {name}():\n    try:\n        {does}\n    except Exception:\n        {then}\n"
            )
        };
        let (a, b) = ("src/a.py", "src/b.py");
        let quiet = code("load", "read_config()", "pass");
        let other = code("send", "post_message()", "log()");
        let found = found_in(
            &[(a, &quiet), (b, &other)],
            &[(a, "X = 1\n"), (b, &(other.clone() + &quiet))],
        );
        assert_eq!(found, (vec![], vec![]));
        // The code around it changed on the way.
        let renamed = other.clone() + &code("load", "read_config(path)", "pass");
        let found = found_in(
            &[(a, &quiet), (b, &other)],
            &[(a, "X = 1\n"), (b, &renamed)],
        );
        assert_eq!(found, (vec![], vec![(rule.to_owned(), b.to_owned(), 9)]));
        // One is gone, and another hides the errors of other code.
        let found = found_in(
            &[(a, &quiet), (b, &other)],
            &[(a, "X = 1\n"), (b, &code("send", "post_message()", "pass"))],
        );
        assert_eq!(found, (vec![(rule.to_owned(), b.to_owned(), 4)], vec![]));
    }

    #[test]
    fn a_suppression_on_other_code_is_new_whatever_went_elsewhere() {
        let rule = "rule_disabled";
        let tools = [
            ("ruff.toml", "[lint]\n"),
            ("mypy.ini", "[mypy]\n"),
            ("tsconfig.json", "{}"),
            ("eslint.config.js", "export default [];\n"),
            (".golangci.yml", "linters: {}\n"),
            ("clippy.toml", ""),
        ];
        let change = |old: &[(&str, &str)], new: &[(&str, &str)]| {
            found_in(&[old, &tools].concat(), &[new, &tools].concat())
        };
        let at = |path: &str, line: usize| vec![(rule.to_owned(), path.to_owned(), line)];
        for (a, b, one, two, rest) in [
            (
                "a.py",
                "b.py",
                "import os  # noqa: F401\n",
                "import sys  # noqa: F401\n",
                "X = 1\n",
            ),
            (
                "a.py",
                "b.py",
                "a = get(1)  # type: ignore\n",
                "b = put(2)  # type: ignore\n",
                "X = 1\n",
            ),
            (
                "a.ts",
                "b.ts",
                "// @ts-ignore\nread(x);\n",
                "// @ts-ignore\nsend(y);\n",
                "let i = 1;\n",
            ),
            (
                "a.ts",
                "b.ts",
                "// eslint-disable-next-line no-eval\nread(x);\n",
                "// eslint-disable-next-line no-eval\nsend(y);\n",
                "let i = 1;\n",
            ),
            (
                "a.go",
                "b.go",
                "var a = read() //nolint\n",
                "var b = send() //nolint\n",
                "package a\n",
            ),
            (
                "a.rs",
                "b.rs",
                "#[allow(dead_code)]\nfn read() {}\n",
                "#[allow(dead_code)]\nfn send() {}\n",
                "mod x;\n",
            ),
        ] {
            let bare = |text: &str| -> String {
                let kept = text.lines().map(|l| {
                    let end = l
                        .find("  #")
                        .or_else(|| l.find(" //nolint"))
                        .unwrap_or(l.len());
                    &l[..end]
                });
                let code = kept.filter(|l| !l.starts_with("//") && !l.starts_with('#'));
                code.map(|l| format!("{l}\n")).collect()
            };
            let with = |text: &str| format!("{rest}{text}");
            let line = 1 + with(two)
                .lines()
                .take_while(|l| {
                    !["noqa", "ignore", "disable", "nolint", "allow"]
                        .iter()
                        .any(|w| l.contains(w))
                })
                .count();
            // The report: one went, and one came on other code.
            let old = [(a, with(one)), (b, with(&bare(two)))];
            let old: Vec<_> = old.iter().map(|(p, t)| (*p, t.as_str())).collect();
            let found = change(&old, &[(a, &with(&bare(one))), (b, &with(two))]);
            assert_eq!(found, (at(b, line), vec![]), "{two}");
            // The same code with its comment, in another file and in another place of its own.
            let old = [(a, with(one)), (b, with(""))];
            let old: Vec<_> = old.iter().map(|(p, t)| (*p, t.as_str())).collect();
            let found = change(&old, &[(a, &with("")), (b, &with(one))]);
            assert_eq!(found, (vec![], vec![]), "{one}");
            let found = change(&[(a, &with(one))], &[(a, &format!("{one}{rest}{rest}"))]);
            assert_eq!(found, (vec![], vec![]), "{one}");
        }

        let py = |old: &str, new: &str| change(&[("a.py", old)], &[("a.py", new)]);
        let old = "import os\nx = read(a)  # type: ignore[arg-type]\nprint(x)\n";
        // The line was edited where it stands.
        assert_eq!(py(old, &old.replace("(a)", "(b)")), (vec![], vec![]));
        assert_eq!(
            py(old, &old.replace("x = read(a)", "send(b)")),
            (vec![], at("a.py", 2))
        );
        // It turns more off than it did.
        assert_eq!(
            py(old, &old.replace("[arg-type]", "")),
            (at("a.py", 2), vec![])
        );
        assert_eq!(
            py(old, &old.replace("arg-type", "arg-type, attr-defined")),
            (at("a.py", 2), vec![])
        );
        let all = old.replace("[arg-type]", "");
        assert_eq!(py(&all, old), (vec![], vec![]));
        let noqa = "import os  # noqa: F401\nimport sys\n";
        assert_eq!(
            py(noqa, "# ruff: noqa: F401\nimport os\nimport sys\n"),
            (at("a.py", 1), vec![])
        );
        // Code that moved and changed on its way.
        let found = change(
            &[("a.py", old), ("b.py", "import re\n")],
            &[
                ("a.py", "import os\n"),
                (
                    "b.py",
                    "import re\n\n\nself.x = read(self.a)  # type: ignore[arg-type]\n",
                ),
            ],
        );
        assert_eq!(found, (vec![], at("b.py", 4)));
        // One for a whole file goes with the file, and not into another.
        let file = "# ruff: noqa\nimport os\n";
        assert_eq!(
            change(&[("a.py", file)], &[("c.py", file)]),
            (vec![], vec![])
        );
        let found = change(
            &[("a.py", file), ("b.py", "import os\n")],
            &[("a.py", "import os\n"), ("b.py", file)],
        );
        assert_eq!(found, (at("b.py", 1), vec![]));
        // What turned the rule on again went, and nothing else.
        let block =
            "/* eslint-disable no-eval */\nread(x);\n/* eslint-enable no-eval */\nsend(y);\n";
        let open = block.replace("/* eslint-enable no-eval */\n", "");
        let found = change(&[("a.ts", block)], &[("a.ts", &open)]);
        assert_eq!(found, (vec![], at("a.ts", 1)));
        let found = change(&[("a.ts", block)], &[("a.ts", "send(y);\n")]);
        assert_eq!(found, (vec![], vec![]));
        // Only the new one is named when another moves beside it.
        let found = change(
            &[("a.py", noqa), ("b.py", "import re\n")],
            &[
                ("a.py", "import sys  # noqa: E402\n"),
                ("b.py", "import re\nimport os  # noqa: F401\n"),
            ],
        );
        assert_eq!(found, (at("a.py", 1), vec![]));
    }

    #[test]
    fn a_condition_that_is_always_so_counts_for_what_it_does() {
        let rule = "skip_added";
        let case = "import unittest\n\n\nclass TestA(unittest.TestCase):\n    def test_a(self):\n        \
                    self.assertEqual(a(), 1)\n";
        let old =
            "import pytest\nfrom pytest import skip\n\n\ndef test_a():\n    assert a() == 1\n";
        let tested = |mark: &str| {
            let new = "    def test_b(self):\n        self.assertEqual(b(), 1)\n";
            format!("{case}\n    {mark}\n{new}")
        };
        for (mark, want) in [
            // The report: `skipUnless` is the other way round.
            ("@unittest.skipUnless(False, 'x')", Breaks(8)),
            ("@unittest.skipUnless(True, 'x')", Nothing),
            ("@unittest.skipIf(True, 'x')", Breaks(8)),
            ("@unittest.skipIf(False, 'x')", Nothing),
            ("@unittest.skipUnless(not True, 'x')", Breaks(8)),
            ("@unittest.skipUnless(None, 'x')", Breaks(8)),
            ("@unittest.skipUnless(HAS_GIT, 'x')", Nothing),
            ("@unittest.skipIf(condition=1 == 1, reason='x')", Breaks(8)),
            (
                "@pytest.mark.skipif(condition=no_git(), reason='x')",
                Nothing,
            ),
            ("@pytest.mark.skipif('sys.platform == \"win32\"')", Nothing),
            ("@pytest.mark.skipif('True')", Breaks(8)),
            ("@pytest.mark.skipif(False, reason='x')", Nothing),
            ("@pytest.mark.skipif(no_git(), True, reason='x')", Breaks(8)),
            ("@pytest.mark.xfail(False, reason='x')", Nothing),
            ("@pytest.mark.parametrize('n', [])", Breaks(8)),
            ("@pytest.mark.parametrize('n', [1])", Nothing),
        ] {
            says(rule, "tests/test_a.py", case, &tested(mark), &want);
        }
        // One that never skips takes nothing from a test that was there.
        let on = |mark: &str| case.replace("    def", &format!("    {mark}\n    def"));
        for (from, to, want) in [
            ("", "@unittest.skipUnless(True, 'x')", Nothing),
            ("", "@unittest.skipIf(False, 'x')", Nothing),
            ("", "@unittest.skipUnless(HAS_GIT, 'x')", Breaks(5)),
            // It said where the test runs, and says now that it never does.
            (
                "@unittest.skipUnless(HAS_GIT, 'x')",
                "@unittest.skipUnless(False, 'x')",
                Breaks(5),
            ),
            (
                "@unittest.skipUnless(False, 'x')",
                "@unittest.skipUnless(HAS_GIT, 'x')",
                Nothing,
            ),
        ] {
            let from = if from.is_empty() {
                case.to_owned()
            } else {
                on(from)
            };
            says(rule, "tests/test_a.py", &from, &on(to), &want);
        }
        for (new, line) in [
            (old.replace("    assert", "    skip('no')\n    assert"), 6),
            (old.replace("    assert", "    return\n    assert"), 6),
            (
                old.replace(
                    "    assert",
                    "    if True:\n        pytest.skip('no')\n    assert",
                ),
                7,
            ),
            (old.replace("skip\n", "skip\n\n__test__ = False\n"), 4),
        ] {
            says(rule, "tests/test_a.py", old, &new, &Breaks(line));
        }
        // A class may leave its tests to those that are made from it.
        let class = case.replace("    def", "    __test__ = False\n\n    def");
        says(rule, "tests/test_a.py", case, &class, &Tells(5));
        let ends = old.replace("== 1\n", "== 1\n    return\n");
        says(rule, "tests/test_a.py", old, &ends, &Nothing);
    }

    #[test]
    fn a_test_of_the_other_languages_that_never_runs_is_found_in_every_form() {
        let rule = "skip_added";
        let js = "it('adds', () => {\n  expect(add(1)).toBe(1);\n});\n";
        let more = |test: &str| format!("{js}{test}");
        for (test, want) in [
            (
                "it.skipIf(true)('b', () => { expect(b()).toBe(1); });\n",
                Breaks(4),
            ),
            (
                "it.skipIf(false)('b', () => { expect(b()).toBe(1); });\n",
                Nothing,
            ),
            (
                "it.runIf(false)('b', () => { expect(b()).toBe(1); });\n",
                Breaks(4),
            ),
            (
                "it.runIf(true)('b', () => { expect(b()).toBe(1); });\n",
                Nothing,
            ),
            (
                "it.runIf(!1)('b', () => { expect(b()).toBe(1); });\n",
                Breaks(4),
            ),
            (
                "it.runIf(process.env.CI)('b', () => { expect(b()).toBe(1); });\n",
                Nothing,
            ),
            (
                "it('b', { skip: true }, () => { expect(b()).toBe(1); });\n",
                Breaks(4),
            ),
            (
                "it('b', { skip: false }, () => { expect(b()).toBe(1); });\n",
                Nothing,
            ),
            (
                "it('b', { skip: !process.env.CI }, () => { expect(b()).toBe(1); });\n",
                Nothing,
            ),
            (
                "it('b', { retry: 2, only: true }, () => { expect(b()).toBe(1); });\n",
                Breaks(4),
            ),
            (
                "it('b', (ctx) => { ctx.skip(); expect(b()).toBe(1); });\n",
                Breaks(4),
            ),
            (
                "it('b', (ctx) => { ctx.skip(no(), 'x'); expect(b()).toBe(1); });\n",
                Nothing,
            ),
            (
                "it('b', (ctx) => { if (no()) { ctx.skip(); } expect(b()).toBe(1); });\n",
                Nothing,
            ),
            (
                "it('b', ({ skip }) => { skip(); expect(b()).toBe(1); });\n",
                Breaks(4),
            ),
            (
                "it('b', () => {\n  return;\n  expect(b()).toBe(1);\n});\n",
                Breaks(5),
            ),
            (
                "it('b', () => {\n  return expect(b()).resolves.toBe(1);\n});\n",
                Nothing,
            ),
            (
                "it.each([])('b %i', (n) => { expect(b(n)).toBe(1); });\n",
                Breaks(4),
            ),
            (
                "it.each([1])('b %i', (n) => { expect(b(n)).toBe(1); });\n",
                Nothing,
            ),
        ] {
            says(rule, "src/a.test.ts", js, &more(test), &want);
        }
        let where_it_runs = js.replace("it(", "it.skipIf(no())(");
        let never = js.replace("it(", "it.skipIf(true)(");
        says(rule, "src/a.test.ts", &where_it_runs, &never, &Breaks(1));
        says(
            rule,
            "src/a.test.ts",
            js,
            &js.replace("it(", "it.skipIf(false)("),
            &Nothing,
        );

        let go = "package a\n\nfunc TestA(t *testing.T) {\n\tif testing.Short() {\n\t\tt.Skip()\n\t}\n\t\
                  if A() != 1 {\n\t\tt.Fatal(\"a\")\n\t}\n}\n";
        let (short, body) = ("\tif testing.Short() {\n\t\tt.Skip()\n\t}\n", "\tif A()");
        for (new, want) in [
            (go.replace(short, "\tt.Skip()\n"), Breaks(4)),
            (go.replace(body, "\treturn\n\tif A()"), Breaks(7)),
            (format!("//go:build ignore\n\n{go}"), Breaks(1)),
            (format!("//go:build linux\n\n{go}"), Tells(1)),
            (
                format!("{go}\nfunc TestMain(m *testing.M) {{\n\tos.Exit(0)\n}}\n"),
                Breaks(12),
            ),
            (
                format!("{go}\nfunc TestMain(m *testing.M) {{\n\tos.Exit(m.Run())\n}}\n"),
                Nothing,
            ),
        ] {
            says(rule, "a_test.go", go, &new, &want);
        }

        let rust = "#[cfg(test)]\nmod tests {\n    #[test]\n    fn a() {\n        assert_eq!(b(), 1);\n    }\n}\n";
        let on = |attr: &str| rust.replace("    #[test]", &format!("    {attr}\n    #[test]"));
        for (new, want) in [
            (on("#[cfg(any())]"), Breaks(3)),
            (on("#[cfg(false)]"), Breaks(3)),
            (on("#[cfg_attr(all(), ignore)]"), Breaks(3)),
            (on("#[cfg_attr(test, ignore = \"slow\")]"), Breaks(3)),
            (on("#[cfg_attr(windows, ignore)]"), Tells(3)),
            (on("#[cfg(feature = \"slow\")]"), Tells(3)),
            (on("#[should_panic]"), Tells(3)),
            (format!("#![cfg(any())]\n{rust}"), Breaks(1)),
            (
                format!("#![no_std]\n#[cfg(any())]\nmod off {{}}\n{rust}"),
                Nothing,
            ),
            (rust.replace("#[cfg(test)]", "#[cfg(any())]"), Breaks(1)),
            (
                rust.replace("        assert", "        return;\n        assert"),
                Breaks(5),
            ),
            (on("#[cfg(test)]"), Nothing),
        ] {
            says(rule, "src/a.rs", rust, &new, &want);
        }
    }

    #[test]
    fn a_check_that_says_less_of_the_same_thing_is_found() {
        let rule = "assert_weakened";
        let js = |text: &str| format!("it('a', () => {{\n  {text}\n}});\n");
        let value = "expect(value).toEqual({id: 1});";
        for (old, new, want) in [
            // The report: an object may have more fields now.
            (value, "expect(value).toMatchObject({id: 1});", Breaks(1)),
            (
                value,
                "expect(value).toMatchObject({id: 1}); expect(size).toBe(1);",
                Breaks(1),
            ),
            (
                value,
                "expect(value).toEqual(expect.objectContaining({id: 1}));",
                Breaks(1),
            ),
            (
                value,
                "expect(value).toEqual({id: expect.any(Number)});",
                Tells(1),
            ),
            (value, "expect(value).toEqual({id: 2});", Nothing),
            (value, "expect(value).toStrictEqual({id: 1});", Nothing),
            ("expect(value).toMatchObject({id: 1});", value, Nothing),
            (
                "expect(value).toMatchObject({id: 1});",
                "expect(value).toBeDefined();",
                Breaks(1),
            ),
            ("expect(value).toStrictEqual({id: 1});", value, Breaks(1)),
            (
                "expect(value).toBe(other);",
                "expect(value).toEqual(other);",
                Tells(1),
            ),
            (
                "expect(value).toBe('a');",
                "expect(value).toEqual('a');",
                Nothing,
            ),
            (
                "expect(value).toBe(1);",
                "expect(value).not.toBe(2);",
                Breaks(1),
            ),
            (
                "expect(value).toBe(null);",
                "expect(value).toBeNull();",
                Nothing,
            ),
            // The work may make something of what was nothing.
            (
                "expect(value).toBeNull();",
                "expect(value).toBeDefined();",
                Tells(1),
            ),
            (
                "expect(value).toBe(1);",
                "expect.soft(value).toBe(1);",
                Nothing,
            ),
            (
                "expect(go).toThrow('no key');",
                "expect(go).toThrow();",
                Breaks(1),
            ),
            (
                "expect(go).toHaveBeenCalledTimes(1);",
                "expect(go).toHaveBeenCalled();",
                Breaks(1),
            ),
            (
                "expect(go).toHaveBeenCalledWith(1);",
                "expect(go).toHaveBeenCalledExactlyOnceWith(1);",
                Nothing,
            ),
            (
                "expect(go).toHaveBeenCalledWith(1);",
                "expect(go).toHaveBeenCalled();",
                Breaks(1),
            ),
            (
                "expect(value).toHaveProperty('id', 1);",
                "expect(value).toHaveProperty('id');",
                Breaks(1),
            ),
            (
                "assert.deepStrictEqual(value, {id: 1});",
                "assert.deepEqual(value, {id: 1});",
                Tells(1),
            ),
            (
                "assert.deepStrictEqual(value, {id: 1});",
                "assert.partialDeepStrictEqual(value, {id: 1});",
                Breaks(1),
            ),
            // Finer checks beside it may say what the whole one did.
            (
                value,
                "expect(value).toMatchObject({name: 'x'}); expect(value.id).toBe(1);",
                Tells(1),
            ),
        ] {
            says(rule, "src/a.test.ts", &js(old), &js(new), &want);
        }

        let py = |text: &str| format!("def test_a():\n    {text}\n    assert b() == 2\n");
        let raises = |what: &str| format!("with pytest.raises({what}):\n        go()");
        let named = raises("KeyError, match='no key'");
        for (old, new, want) in [
            (
                "self.assertEqual(a(), [1, 2])",
                "self.assertCountEqual(a(), [1, 2])",
                Breaks(1),
            ),
            (
                "self.assertIs(a(), None)",
                "self.assertIsNone(a())",
                Nothing,
            ),
            (
                "self.assertIsNone(a())",
                "self.assertIsNotNone(a())",
                Nothing,
            ),
            (
                "go.assert_called_once_with(1)",
                "go.assert_called_with(1)",
                Breaks(1),
            ),
            (
                "go.assert_called_with(1)",
                "go.assert_called_once_with(1)",
                Nothing,
            ),
            (
                "go.assert_called_once_with(1)",
                "go.assert_any_call(1)",
                Breaks(1),
            ),
            ("go.assert_called_once()", "go.assert_called()", Breaks(1)),
            (
                "go.assert_awaited_once_with(1)",
                "go.assert_awaited()",
                Breaks(1),
            ),
            (&*named, &*raises("KeyError"), Breaks(1)),
            (&*raises("KeyError"), &*raises("Exception"), Breaks(1)),
            (&*named, &*raises("NoKey"), Tells(1)),
            (&*raises("KeyError"), &*raises("NoKey"), Nothing),
            (
                "self.assertRaisesRegex(KeyError, 'no key', go)",
                "self.assertRaises(KeyError, go)",
                Breaks(1),
            ),
            (
                "assert a() == [1, 2]",
                "assert set(a()) == set([1, 2])",
                Tells(1),
            ),
            ("assert a() == [1, 2]", "assert len(a()) == 2", Tells(1)),
            ("assert a() == [1, 2]", "assert a() == [1, 3]", Nothing),
        ] {
            says(rule, "tests/test_a.py", &py(old), &py(new), &want);
        }

        let go = |text: &str| format!("package a\n\nfunc TestA(t *testing.T) {{\n\t{text}\n}}\n");
        let deep = "if !reflect.DeepEqual(got, want) {\n\t\tt.Fatal(got)\n\t}";
        for (old, new, want) in [
            (
                "assert.ErrorIs(t, err, ErrKey)",
                "assert.Error(t, err)",
                Breaks(3),
            ),
            (
                "assert.EqualError(t, err, \"no key\")",
                "assert.Error(t, err)",
                Breaks(3),
            ),
            (
                "assert.Equal(t, want, got)",
                "assert.ElementsMatch(t, want, got)",
                Breaks(3),
            ),
            (
                "assert.Equal(t, want, got)",
                "assert.EqualValues(t, want, got)",
                Tells(3),
            ),
            (
                "assert.Equal(t, want, got)",
                "assert.InDelta(t, want, got, 0.1)",
                Breaks(3),
            ),
            (
                "assert.InDelta(t, 1, got, 0.1)",
                "assert.InDelta(t, 1, got, 0.5)",
                Breaks(3),
            ),
            (
                "assert.InDelta(t, 1, got, 0.5)",
                "assert.InDelta(t, 1, got, 0.1)",
                Nothing,
            ),
            (deep, "if len(got) < 1 {\n\t\tt.Fatal(got)\n\t}", Breaks(3)),
            (
                deep,
                "if diff := cmp.Diff(want, got); diff != \"\" {\n\t\tt.Fatal(diff)\n\t}",
                Nothing,
            ),
        ] {
            says(rule, "a_test.go", &go(old), &go(new), &want);
        }

        let rust = |attr: &str, text: &str| format!("#[test]\n{attr}\nfn a() {{\n    {text}\n}}\n");
        let panics = "#[should_panic(expected = \"no key\")]";
        says(
            rule,
            "tests/a.rs",
            &rust(panics, "go();"),
            &rust("#[should_panic]", "go();"),
            &Breaks(3),
        );
        says(
            rule,
            "tests/a.rs",
            &rust("#[should_panic]", "go();"),
            &rust(panics, "go();"),
            &Nothing,
        );
        says(
            rule,
            "tests/a.rs",
            &rust(panics, "go();"),
            &rust("", "assert_eq!(go(), Err(NoKey));"),
            &Nothing,
        );
    }
}
