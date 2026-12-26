//! What a source file says about its tests, for the checks that compare two versions of it
//! (DESIGN.md §27.8 rules 11 and 14). Python is parsed (`python::reading`). The other languages
//! are read here by their brackets, with comments and strings taken out first.

use std::sync::LazyLock;

use regex::{Match, Regex};

use super::asserts::{
    Check, Conditions, Lang, any_text, are_idle, is_plain, js_assert, js_matcher, testify,
};

/// One test, by the name its runner gives it in its file.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Test {
    pub name: String,
    pub line: usize,
    pub asserts: usize,
    /// How many of them ask for one exact value.
    pub exact: usize,
    /// How many of these ask for nothing to be there. Work that makes something of it may ask
    /// for less then.
    pub none: usize,
    /// How many ask for one, for a part of one, or for any but one.
    pub partial: usize,
    /// Those that say what they are about and what they expect of it.
    pub checks: Vec<Check>,
    /// The difference that each of those which compare two values lets pass: 0 for an exact one,
    /// and infinite where the text does not say it.
    pub within: Vec<f64>,
    /// Some of what it asserts may stand in a helper, or in one body for many rows.
    pub indirect: bool,
    /// Its text without comments and layout. Empty for Python, which compares syntax trees.
    pub code: String,
}

/// A handler that says nothing of the error it takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Quiet {
    /// It lets every error pass.
    Every,
    /// It has nothing in it, in a language where an error can also be a plain answer.
    Empty,
    /// All it does is to leave.
    Leaves,
}

/// A handler of errors, with its first and its last line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Handler {
    pub from: usize,
    pub to: usize,
    /// Its first line without the name it gives to the error.
    pub head: String,
    /// `None` when it does something with the error.
    pub quiet: Option<Quiet>,
}

/// Something that keeps a test from running, or all others.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Mark {
    /// The test or the group it is on, empty for the file.
    pub owner: String,
    pub what: String,
    pub line: usize,
    /// It depends on where the test runs.
    pub conditional: bool,
    /// It may be right where a test was, so that is for the judge.
    pub told: bool,
}

impl Mark {
    /// Whether it does to its test what `old` did already. One that said where the test runs
    /// does not stand for one that always stops it.
    pub fn is_as(&self, old: &Self) -> bool {
        let alike = self.what == old.what || self.stops() && old.stops();
        self.owner == old.owner && alike && (self.conditional || !old.conditional)
    }

    /// Whether `old` kept the test from running anywhere, or hid that it fails, and this one
    /// does so at some places at most.
    pub fn is_less_than(&self, old: &Self) -> bool {
        let less = old.stops() || !old.others() && self.conditional;
        let on = old.owner.is_empty() || old.is_on(&self.owner);
        on && !old.conditional && less && !self.told && !self.others()
    }

    /// Whether the test does not run where it holds.
    fn stops(&self) -> bool {
        let runs = [
            "xfail",
            "expectedFailure",
            "fails",
            "failing",
            "should_panic",
        ];
        !runs.contains(&&*self.what) && !self.others()
    }

    /// Whether it stops the other tests.
    fn others(&self) -> bool {
        self.what == "only"
    }

    /// Whether it is on the test `name`, or on a group around it.
    pub fn is_on(&self, name: &str) -> bool {
        name.strip_prefix(self.owner.as_str()).is_some_and(|rest| {
            rest.is_empty() || rest.starts_with("::") || rest.starts_with(" > ")
        })
    }
}

/// What one version of a file holds.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Source {
    pub tests: Vec<Test>,
    pub marks: Vec<Mark>,
    pub handlers: Vec<Handler>,
    /// The comments, and in Rust the attributes, each with its first line.
    pub comments: Vec<(usize, String)>,
}

impl Source {
    /// Read a file in `lang`, a name of `testfiles::language`. `None` when it does not parse.
    pub fn read(lang: &str, data: &[u8]) -> Option<Self> {
        if lang == "python" {
            return super::python::reading::read(data);
        }
        let text = std::str::from_utf8(data).ok()?;
        let masked = Masked::new(lang, text).without_dead();
        let mut found = match lang {
            "js" => js(text, &masked),
            "go" => go(text, &masked),
            _ => rust(&masked),
        };
        found.comments.extend(masked.comments(text));
        Some(found)
    }
}

/// A text of the same length and lines, with spaces in the place of comments and of what is
/// inside strings. The quotes stay.
pub(super) struct Masked {
    pub code: String,
    /// The same with its strings, and without its comments.
    pub plain: String,
    comments: Vec<(usize, usize)>,
}

impl Masked {
    fn new(lang: &str, text: &str) -> Self {
        let bytes = text.as_bytes();
        let mut out = bytes.to_vec();
        let mut comments = Vec::new();
        let mut blank = |from: usize, to: usize| {
            for b in &mut out[from..to] {
                if *b != b'\n' {
                    *b = b' ';
                }
            }
        };
        let find = |from: usize, what: &str| {
            text.get(from..)
                .and_then(|rest| rest.find(what))
                .map_or(bytes.len(), |at| from + at)
        };
        let mut at = 0;
        // The last character of code that is no space, for what a `/` starts in JavaScript.
        let mut before = b'(';
        while at < bytes.len() {
            let c = bytes[at];
            let next = bytes.get(at + 1).copied();
            let end = match (c, next) {
                (b'/', Some(b'/')) => {
                    let end = find(at, "\n");
                    comments.push((at, end));
                    blank(at, end);
                    end
                }
                (b'/', Some(b'*')) => {
                    let end = (find(at + 2, "*/") + 2).min(bytes.len());
                    comments.push((at, end));
                    blank(at, end);
                    end
                }
                (b'`', _) if lang != "rust" => {
                    let end = quoted(bytes, at, lang == "js", false);
                    blank(at + 1, end.saturating_sub(1).max(at + 1));
                    end
                }
                (b'r', Some(b'"' | b'#')) if lang == "rust" && !word(before) => {
                    let hashes = bytes[at + 1..].iter().take_while(|b| **b == b'#').count();
                    let open = at + 1 + hashes;
                    if bytes.get(open) == Some(&b'"') {
                        let close = format!("\"{}", "#".repeat(hashes));
                        let end = (find(open + 1, &close) + close.len()).min(bytes.len());
                        blank(open + 1, end.saturating_sub(close.len()).max(open + 1));
                        end
                    } else {
                        at + 1
                    }
                }
                // A lifetime is no character: 'a has no quote after it.
                (b'\'', _)
                    if lang == "rust"
                        && next != Some(b'\\')
                        && bytes.get(at + 2) != Some(&b'\'') =>
                {
                    at + 1
                }
                (b'"' | b'\'', _) => {
                    let end = quoted(bytes, at, true, lang != "rust");
                    blank(at + 1, end.saturating_sub(1).max(at + 1));
                    end
                }
                (b'/', _) if lang == "js" && b"(,=:[!&|?{};+-*%<>~^".contains(&before) => {
                    let end = expression(bytes, at);
                    blank(at + 1, end.saturating_sub(1).max(at + 1));
                    end
                }
                _ => at + 1,
            };
            if !c.is_ascii_whitespace() && comments.last().is_none_or(|(from, _)| *from != at) {
                before = bytes[end - 1];
            }
            at = end;
        }
        let mut plain = bytes.to_vec();
        for (from, to) in &comments {
            plain[*from..*to].copy_from_slice(&out[*from..*to]);
        }
        // A string that nothing ends can leave a part of its last character. The places have to
        // be the same in all three texts.
        let owned = |bytes: Vec<u8>| {
            String::from_utf8(bytes).unwrap_or_else(|e| {
                let ascii = |b: u8| if b.is_ascii() { b as char } else { ' ' };
                e.into_bytes().into_iter().map(ascii).collect()
            })
        };
        Self {
            code: owned(out),
            plain: owned(plain),
            comments,
        }
    }

    fn comments(&self, text: &str) -> Vec<(usize, String)> {
        let mut found = Vec::new();
        for (from, to) in &self.comments {
            let first = line(&self.code, *from);
            let lines = text[*from..*to].lines().enumerate();
            found.extend(lines.map(|(i, l)| (first + i, l.to_owned())));
        }
        found
    }

    /// The attributes of Rust that begin a line, each as long as it is, with its first line.
    fn attributes(&self) -> Vec<(usize, String)> {
        let mut found = Vec::new();
        let (mut at, mut starts) = (0, true);
        while let Some(c) = self.code[at..].chars().next() {
            let sign = &self.code[at..];
            let open = sign.starts_with('#').then(|| {
                let after = sign[1..].trim_start().trim_start_matches('!').trim_start();
                after
                    .starts_with('[')
                    .then_some(at + sign.len() - after.len())
            });
            if let Some(open) = open.flatten().filter(|_| starts) {
                let end = self.close(open);
                found.push((line(&self.code, at), self.code[at..end].to_owned()));
                at = end;
                continue;
            }
            starts = c == '\n' || starts && c.is_whitespace();
            at += c.len_utf8();
        }
        found
    }

    /// The end of the bracket that opens at `at`, after its closing one.
    pub fn close(&self, at: usize) -> usize {
        let mut depth = 0usize;
        for (i, b) in self.code.bytes().enumerate().skip(at) {
            match b {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return i + 1;
                    }
                }
                _ => {}
            }
        }
        self.code.len()
    }

    /// What stands between the commas of the bracket that opens at `at`. Empty when nothing
    /// closes it.
    fn arguments(&self, at: usize) -> Vec<&str> {
        let places = self.places(at).into_iter();
        places.map(|(from, to)| &self.code[from..to]).collect()
    }

    /// The same with its strings, in one line each.
    pub fn texts(&self, at: usize) -> Vec<String> {
        let places = self.places(at).into_iter();
        places
            .map(|(from, to)| squeezed(&self.plain[from..to]))
            .collect()
    }

    pub fn places(&self, at: usize) -> Vec<(usize, usize)> {
        let inside = self.code.get(at + 1..self.close(at) - 1);
        let inside = inside.unwrap_or_default();
        let mut found = Vec::new();
        let (mut depth, mut from) = (0usize, 0);
        let ends = inside.bytes().chain(*b",").enumerate();
        for (to, b) in ends {
            match b {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth = depth.saturating_sub(1),
                b',' if depth == 0 || to == inside.len() => {
                    let text = &inside[from..to];
                    let start = at + 1 + from + (text.len() - text.trim_start().len());
                    if !text.trim().is_empty() {
                        found.push((start, start + text.trim().len()));
                    }
                    from = to + 1;
                }
                _ => {}
            }
        }
        found
    }

    /// The first `return` in the block that opens at `open` that always leaves it before the
    /// rest. `returns` holds how one ends in this language.
    fn returns_early(&self, open: usize, returns: &Regex) -> Option<usize> {
        let end = self.close(open);
        returns
            .find_iter(&self.code[open..end])
            .map(|m| (open + m.start(), open + m.end()))
            .find(|(at, after)| {
                let left = |c: char| c == ';' || c == '}' || c.is_whitespace();
                let rest = &self.code[*after..(end - 1).max(*after)];
                self.is_reached(open, *at) && !rest.trim_start_matches(left).is_empty()
            })
            .map(|(at, _)| at)
    }

    /// Whether what stands at `at` always runs when the block that opens at `open` does: no
    /// condition is around it, or one that always holds.
    fn is_reached(&self, open: usize, at: usize) -> bool {
        let mut around = Vec::new();
        for (i, b) in self.code[open..at].bytes().enumerate() {
            match b {
                b'(' | b'[' | b'{' => around.push(open + i),
                b')' | b']' | b'}' => {
                    around.pop();
                }
                _ => {}
            }
        }
        let holds = |at: usize| {
            self.condition(at)
                .is_none_or(|c| constant(&c) == Some(true))
        };
        let block = |at: &usize| self.code.as_bytes()[*at] == b'{' && holds(*at);
        around.first() == Some(&open) && around[1..].iter().all(block) && holds(at)
    }

    /// Under what the statement or the block at `at` runs, when that is not always so.
    fn condition(&self, at: usize) -> Option<String> {
        static IF: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?:^|[^\w.])if\b([^{};]*)$").expect("conditions"));
        static OTHER: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?:=>|=|\)|,|\||\b(?:else|loop|do|try|unsafe|async|move|select)|\bdefault\s*:|\b(?:while|for|match|switch|case|fn|func|function|catch|with|class|struct|impl|trait|mod)\b[^{};]*)$")
                .expect("what a block can belong to")
        });
        let block = self.code.as_bytes()[at] == b'{';
        // The statement it ends or belongs to.
        let whole = self.code[..at].trim_end();
        let begins = whole.rfind(['{', '}', ';']).map_or(0, |at| at + 1);
        let before = &whole[begins..];
        if let Some(found) = IF.captures(before) {
            let start = found.get(0).expect("always there").start();
            if before[..=start].trim_end().ends_with("else") {
                return Some("unknown".to_owned());
            }
            let said = found[1].trim();
            // `if (a) return` has its condition in brackets, and what follows them is no part.
            let open = found.get(1).expect("always there").start();
            let open = open + found[1].len() - found[1].trim_start().len();
            let whole = said.starts_with('(') && self.close(begins + open) == whole.len();
            if whole || block {
                let inside = said.strip_prefix('(').and_then(|s| s.strip_suffix(')'));
                return Some(inside.filter(|_| whole).unwrap_or(said).to_owned());
            }
            // `if (a) go()` ended on a line before this one.
            return None;
        }
        if block {
            // `if unsafe { root() } == 0 {` has a condition that is not read here.
            return (!before.trim().is_empty()).then(|| "unknown".to_owned());
        }
        // A call that ended without a semicolon is no condition of a statement on a new line.
        let ended = |m: &Match<'_>| m.as_str() == ")";
        let other = OTHER.find(before).filter(|m| !ended(m));
        other.map(|_| "unknown".to_owned())
    }

    /// Take out what stands under a condition that never holds.
    fn without_dead(mut self) -> Self {
        static IF: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"\bif\s*(\(\s*!?\w+\s*\)|\s!?\w+)\s*\{").expect("plain conditions")
        });
        let blocks = IF.captures_iter(&self.code).filter_map(|m| {
            let never = constant(m[1].trim_matches(['(', ')', ' '])) == Some(false);
            let open = m.get(0).expect("always there").end();
            never.then(|| (open, self.close(open - 1) - 1))
        });
        for (from, to) in blocks.collect::<Vec<_>>() {
            for text in [&mut self.code, &mut self.plain] {
                let blank: String = text[from.min(to)..to]
                    .chars()
                    .flat_map(|c| {
                        let with = if c == '\n' { '\n' } else { ' ' };
                        std::iter::repeat_n(with, c.len_utf8())
                    })
                    .collect();
                text.replace_range(from.min(to)..to, &blank);
            }
        }
        self
    }

    fn handler(&self, from: usize, open: usize, every: Quiet) -> Handler {
        static NAME: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"\bErr\s*\([^()]*\)|\.?\s*\bcatch\b.*").expect("names of errors")
        });
        static LEAVES: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^(?:return(?:\s+(?:null|undefined|false|nil|None|Ok\(\(\)\)))?|continue|break)\s*;?$")
                .expect("ways to leave")
        });
        let bracket = matches!(self.code.as_bytes()[open], b'{' | b'(');
        let end = if bracket {
            self.close(open)
        } else {
            // `Err(e) => report(e),`
            let rest = self.code[open..].find([',', '\n']);
            rest.map_or(self.code.len(), |at| open + at + 1)
        };
        let inside = if bracket { open + 1 } else { open };
        let inside = self.code.get(inside..end - 1).unwrap_or_default().trim();
        let quiet = match inside {
            "" | ";" if bracket => Some(every),
            _ if LEAVES.is_match(inside) => Some(Quiet::Leaves),
            _ => None,
        };
        let head = squeezed(&self.code[from..open]);
        let head = NAME.replace(&head, |found: &regex::Captures<'_>| {
            let known = found[0].starts_with("Err");
            if known { "Err" } else { "catch" }
        });
        Handler {
            from: line(&self.code, from),
            to: line(&self.code, end - 1),
            head: head.into_owned(),
            quiet,
        }
    }

    /// How deep in brackets `at` is, counted from `from`.
    fn depth(&self, from: usize, at: usize) -> usize {
        self.code[from..at]
            .bytes()
            .fold(0usize, |depth, b| match b {
                b'(' | b'[' | b'{' => depth + 1,
                b')' | b']' | b'}' => depth.saturating_sub(1),
                _ => depth,
            })
    }
}

fn word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// The end of the string that opens at `at`, after its closing quote. One of a single line ends
/// with the line.
fn quoted(bytes: &[u8], at: usize, escapes: bool, one_line: bool) -> usize {
    let mut i = at + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if escapes => i += 1,
            b if b == bytes[at] => return i + 1,
            b'\n' if one_line => return i,
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

/// The end of the regular expression that opens at `at`. A `/` without one is a division.
fn expression(bytes: &[u8], at: usize) -> usize {
    let (mut i, mut class) = (at + 1, false);
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b'[' => class = true,
            b']' => class = false,
            b'/' if !class => return i + 1,
            b'\n' => return at + 1,
            _ => {}
        }
        i += 1;
    }
    at + 1
}

/// The number of the line that holds the byte `at`, from 1.
pub(super) fn line(text: &str, at: usize) -> usize {
    1 + text.as_bytes()[..at]
        .iter()
        .filter(|b| **b == b'\n')
        .count()
}

pub(super) fn squeezed(code: &str) -> String {
    code.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Asserting helpers a test may call, by their usual names.
static HELPER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:check|verify|require|expect|assert)[A-Z_]\w*\s*\(").expect("helpers")
});

fn matches(pattern: &Regex, code: &str) -> usize {
    pattern.find_iter(code).count()
}

/// How far apart two numbers may be that are the same to so many digits.
pub(super) fn half_of_digit(digits: f64) -> f64 {
    0.5 * 10f64.powf(-digits)
}

/// Whether an expression is always true or always false, in a language with these brackets. What
/// is in its strings was taken out.
fn constant(code: &str) -> Option<bool> {
    static SAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(\w+)\s*(===?|!==?)\s*(\w+)$").expect("comparisons of plain values")
    });
    let code = code.trim();
    if let Some(not) = code.strip_prefix('!') {
        return constant(not).map(|b| !b);
    }
    if let Some(sides) = SAME.captures(code)
        && is_plain(&sides[1])
        && is_plain(&sides[3])
    {
        return Some((sides[1] == sides[3]) == sides[2].starts_with('='));
    }
    match code {
        "true" => Some(true),
        "false" | "null" | "undefined" => Some(false),
        // One string, and not an expression that begins with one.
        _ if code.starts_with(['"', '\'']) => is_plain(code).then_some(code.len() > 2),
        _ => code.parse::<f64>().ok().map(|n| n != 0.0),
    }
}

/// The options of a test that keep it, or the others, from running.
const JS_OPTIONS: [&str; 5] = ["skip", "only", "todo", "fails", "failing"];

fn js(text: &str, masked: &Masked) -> Source {
    static CALL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?x)(?:^|[^.\w$])(?P<word>[xf]?(?:describe|it|test)|suite|context)
            (?P<how>(?:\s*\.\s*(?:skip|only|todo|fails|failing|concurrent|sequential|each|for|skipIf|runIf)\b)*)
            \s*(?P<open>[(`])"#,
        )
        .expect("test calls")
    });
    static EXPECT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\bexpect(?:\s*\.\s*(?:soft|poll|element))?\s*\(").expect("expectations")
    });
    static MATCHER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?P<how>(?:\s*\.\s*(?:not|resolves|rejects)\b)*)\s*\.\s*(?P<name>\w+)\s*\(")
            .expect("matchers")
    });
    static ASSERT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\bassert(?:\.(\w+))*\s*\(").expect("asserts"));
    static CLOSE_TO: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\.\s*toBeCloseTo\s*\(").expect("tolerances"));
    static CATCH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"\bcatch\s*(?:\([^()]*\)\s*)?\{|\.\s*catch\s*\(\s*(?:async\s+)?(?:(?:\([^()]*\)|\w+)\s*=>|function\b\s*\w*\s*\([^()]*\))\s*\{",
        )
        .expect("handlers")
    });
    static SKIPS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\b(?:t|ctx|context|this)\s*\.\s*skip\s*\(").expect("skips"));
    static OWN_SKIP: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:^|[^.\w$])(skip\s*\()").expect("skips by name"));
    static TAKES_SKIP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\(\s*\{[^{}]*\bskip\b[^{}]*\}[^()]*\)\s*=>").expect("tests that take skip")
    });
    static BLOCK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"=>\s*\{|\bfunction\b[^{}()]*\([^()]*\)\s*\{").expect("callbacks")
    });
    // One that gives back nothing that could still fail.
    static RETURN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"\breturn(?:[ \t]+(?:undefined|null|true|false|void 0|\d+|""|''|Promise\.resolve\(\)))?[ \t\r]*(?:[;\n]|\})"#)
            .expect("returns")
    });

    let code = &masked.code;
    let mut found = Source::default();
    // The groups that are open, each with its end.
    let mut groups: Vec<(usize, String)> = Vec::new();
    for call in CALL.captures_iter(code) {
        let word = &call["word"];
        let how = &call["how"];
        let rows = how.contains("each") || how.contains(".for");
        let mut open = call.name("open").expect("always there").start();
        // The condition of `skipIf` and `runIf`, when the text says how it ends.
        let mut always = None;
        let mut no_rows = false;
        // `each(rows)("name", ...)`: the name is in the second pair.
        if rows {
            let after = if code.as_bytes()[open] == b'`' {
                quoted(code.as_bytes(), open, true, false)
            } else {
                let rows = masked.arguments(open);
                no_rows = matches!(&rows[..], [rows] if squeezed(rows).replace(' ', "") == "[]");
                masked.close(open)
            };
            let Some(at) = code[after..].find(|c: char| !c.is_whitespace()) else {
                continue;
            };
            open = after + at;
        } else if how.contains("If") {
            let condition = masked.arguments(open).first().copied();
            always = condition.and_then(constant);
            open = masked.close(open);
        }
        if code.as_bytes().get(open) != Some(&b'(') {
            continue;
        }
        let end = masked.close(open);
        let start = call.name("word").expect("always there").start();
        groups.retain(|(end, _)| *end > start);
        let inside = &code[open + 1..end.max(open + 1)];
        let Some(quote) = inside.find(|c: char| !c.is_whitespace()) else {
            continue;
        };
        let quote = open + 1 + quote;
        if !matches!(code.as_bytes()[quote], b'"' | b'\'' | b'`') {
            continue;
        }
        let title = quoted(code.as_bytes(), quote, false, false);
        let title = text[quote + 1..title.saturating_sub(1).max(quote + 1)].replace('\\', "");
        let mut name: Vec<&str> = groups.iter().map(|(_, g)| g.as_str()).collect();
        name.push(&title);
        let name = name.join(" > ");
        let at = line(code, start);
        let mark = |what: &str, line: usize, conditional: bool| Mark {
            owner: name.clone(),
            what: what.to_owned(),
            line,
            conditional,
            told: false,
        };
        for part in how.split('.').map(str::trim) {
            let stops = match part {
                "skipIf" => always,
                "runIf" => always.map(|runs| !runs),
                _ if JS_OPTIONS.contains(&part) => Some(true),
                _ => continue,
            };
            if stops != Some(false) {
                found.marks.push(mark(part, at, stops.is_none()));
            }
        }
        if word.starts_with('x') {
            found.marks.push(mark("skip", at, false));
        } else if word.starts_with('f') {
            found.marks.push(mark("only", at, false));
        }
        if no_rows {
            found.marks.push(mark("each([])", at, false));
        }
        // `it("name", { skip: true }, ...)`
        for (from, _) in masked.places(open).into_iter().skip(1) {
            if code.as_bytes()[from] != b'{' {
                continue;
            }
            for option in masked.arguments(from) {
                let (key, value) = option.split_once(':').unwrap_or((option, ""));
                let stops = constant(value);
                if JS_OPTIONS.contains(&key.trim()) && stops != Some(false) {
                    found.marks.push(mark(key.trim(), at, stops.is_none()));
                }
            }
        }
        let body = &code[open..end];
        if word.ends_with("it") || word.ends_with("test") {
            let mut blocks = BLOCK.find_iter(body).map(|m| open + m.end() - 1);
            let block = blocks.find(|at| masked.depth(open, *at) == 1);
            let own = OWN_SKIP
                .captures_iter(body)
                .filter_map(|m| m.get(1))
                .filter(|_| TAKES_SKIP.is_match(body));
            for skip in SKIPS.find_iter(body).chain(own) {
                let (from, args) = (open + skip.start(), open + skip.end() - 1);
                let stops = match masked.arguments(args).first() {
                    Some(when) if !when.starts_with(['"', '\'', '`']) => constant(when),
                    _ => Some(true),
                };
                let first = block.is_some_and(|b| from > b && masked.is_reached(b, from));
                if stops != Some(false) {
                    let conditional = !first || stops.is_none();
                    found
                        .marks
                        .push(mark("skip()", line(code, from), conditional));
                }
            }
            let early = block.and_then(|block| masked.returns_early(block, &RETURN));
            if let Some(from) = early {
                found.marks.push(mark("return", line(code, from), false));
            }

            let conditions = Conditions {
                masked,
                lang: Lang::Js,
            };
            let mut asked = Vec::new();
            let mut asserts = 0;
            for expect in EXPECT.find_iter(body) {
                asserts += 1;
                let on = open + expect.end() - 1;
                let after = masked.close(on).min(end);
                if let Some(said) = MATCHER.captures(&code[after..end]) {
                    let to = masked.texts(after + said[0].len() - 1);
                    let not = said["how"].contains("not");
                    let on = masked.places(on);
                    asked.push(js_matcher(&conditions, &on, &said["name"], not, to));
                }
            }
            for assert in ASSERT.captures_iter(body) {
                asserts += 1;
                let whole = assert.get(0).expect("always there");
                let name = assert.get(1).map_or("", |n| n.as_str());
                asked.push(js_assert(&conditions, name, open + whole.end() - 1));
            }
            asserts -= asked.iter().filter(|a| a.idle).count();
            let exact = asked.iter().filter(|a| a.exact).count();
            let near = CLOSE_TO.find_iter(body).map(|m| {
                let from = open + m.end() - 1;
                match masked.arguments(from).get(1) {
                    Some(digits) => digits.parse().map_or(f64::INFINITY, half_of_digit),
                    None => half_of_digit(2.0),
                }
            });
            found.tests.push(Test {
                name,
                line: at,
                asserts,
                exact,
                none: asked.iter().filter(|a| a.none).count(),
                partial: asked.iter().filter(|a| a.partial).count(),
                within: near.chain(std::iter::repeat_n(0.0, exact)).collect(),
                checks: asked.into_iter().flat_map(|a| a.checks).collect(),
                indirect: rows || HELPER.is_match(body),
                code: squeezed(&masked.plain[open..end]),
            });
        } else {
            groups.push((end, title));
        }
    }
    let handler = |m: Match<'_>| masked.handler(m.start(), m.end() - 1, Quiet::Every);
    found.handlers = CATCH.find_iter(code).map(handler).collect();
    found
}

fn go(text: &str, masked: &Masked) -> Source {
    static TEST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)^func\s+(Test\w*)\s*\(\s*(\w+)[^)]*\)\s*(\{)").expect("Go tests")
    });
    static ASSERT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b\w+\.(?:Error|Errorf|Fatal|Fatalf|Fail|FailNow)\s*\(|\b(?:assert|require)\.\w+\s*\(")
            .expect("Go asserts")
    });
    // Those that stand in no assert that is read. `cmp.Diff` is one by the `!=` beside it.
    static EXACT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"!=|==|\breflect\.DeepEqual\s*\(|\b(?:slices|maps|bytes|cmp)\.Equal\s*\(")
            .expect("Go comparisons")
    });
    static SAYS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\b(?:assert|require)\.(\w+)\s*\(").expect("Go checks"));
    static IF: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\bif\s[^{}]*\{").expect("Go conditions"));
    static FAILS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b\w+\.(?:Error|Errorf|Fatal|Fatalf|Fail|FailNow)\s*\(").expect("Go failures")
    });
    static T: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:t|tb|b|f|\w+\.T\(\))$").expect("the test itself"));
    static SKIP: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\b\w+\.Skip(?:f|Now)?\s*\(").expect("Go skips"));
    static BUILD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^//(?:go:build|\s*\+build)\s+(.*)$").expect("Go build tags"));
    static RETURN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\breturn[ \t\r]*(?:[;\n]|\})").expect("returns"));
    static ERROR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\bif\s+(?:[^{};\n]*;\s*)?(?:err\w*|\w*Err)\s*!=\s*nil\s*\{|\bif\s+\w+\s*:=\s*recover\(\)\s*;\s*\w+\s*!=\s*nil\s*\{")
            .expect("Go handlers")
    });

    let code = &masked.code;
    let mut found = Source::default();
    let mark = |owner: &str, what: &str, line: usize, conditional: bool| Mark {
        owner: owner.to_owned(),
        what: what.to_owned(),
        line,
        conditional,
        told: false,
    };
    // Which files a build takes stands before the package.
    for (at, end) in &masked.comments {
        if code[..*at].trim().is_empty()
            && let Some(tag) = BUILD.captures(&text[*at..*end])
        {
            let never = tag[1].trim() == "ignore";
            found.marks.push(Mark {
                told: !never,
                ..mark("", "go:build", line(code, *at), !never)
            });
        }
    }
    for test in TEST.captures_iter(code) {
        let open = test.get(3).expect("always there").start();
        let end = masked.close(open);
        let body = &code[open..end];
        let name = test[1].to_owned();
        if name == "TestMain" {
            // It runs all the others, by what it was given.
            let given = Regex::new(&format!(r"\b{}\b", &test[2])).expect("a word");
            if !given.is_match(body) {
                found
                    .marks
                    .push(mark("", "TestMain runs none", line(code, open), false));
            }
        }
        for skip in SKIP.find_iter(body) {
            let from = open + skip.start();
            let conditional = !masked.is_reached(open, from);
            found
                .marks
                .push(mark(&name, "Skip", line(code, from), conditional));
        }
        if let Some(from) = masked.returns_early(open, &RETURN) {
            found
                .marks
                .push(mark(&name, "return", line(code, from), false));
        }
        let conditions = Conditions {
            masked,
            lang: Lang::Go,
        };
        let mut idle = 0;
        let mut checks = Vec::new();
        let mut read: Vec<(usize, usize)> = Vec::new();
        let mut take = |span: (usize, usize), said: Vec<Check>| {
            let some = !said.is_empty();
            let said: Vec<_> = said.into_iter().filter_map(Check::settled).collect();
            idle += usize::from(some && are_idle(&said));
            checks.extend(said);
            read.push(span);
        };
        for said in SAYS.captures_iter(body) {
            let args = open + said.get(0).expect("always there").end() - 1;
            let mut of = masked.places(args);
            if of.first().is_some_and(|(a, b)| T.is_match(&code[*a..*b])) {
                of.remove(0);
            }
            take(
                (args, masked.close(args)),
                testify(&conditions, &said[1], &of),
            );
        }
        // `if got != want { t.Fatal(..) }`
        for found in IF.find_iter(body) {
            let block = open + found.end() - 1;
            let inside = &code[block..masked.close(block)];
            let fails = |m: Match<'_>| masked.depth(block, block + m.start()) == 1;
            if !FAILS.find_iter(inside).any(fails) {
                continue;
            }
            let from = open + found.start() + 2;
            let from = code[from..block]
                .rfind(';')
                .map_or(from, |at| from + at + 1);
            take((from, block), conditions.says((from, block), false));
        }
        let within = checks.iter().filter(|c| c.within > 0.0);
        let within: Vec<f64> = within.map(|c| c.within).collect();
        let other = EXACT.find_iter(body).filter(|m| {
            let at = open + m.start();
            !read.iter().any(|(from, to)| (*from..*to).contains(&at))
        });
        let exact = checks.iter().filter(|c| c.exact).count() + other.count();
        found.tests.push(Test {
            name,
            line: line(code, open),
            asserts: matches(&ASSERT, body).saturating_sub(idle),
            exact,
            none: checks.iter().filter(|c| c.exact && c.nothing()).count(),
            partial: exact,
            checks,
            within,
            indirect: HELPER.is_match(body),
            code: squeezed(&masked.plain[open..end]),
        });
    }
    let handler = |m: Match<'_>| masked.handler(m.start(), m.end() - 1, Quiet::Every);
    found.handlers = ERROR.find_iter(code).map(handler).collect();
    found
}

/// Whether a condition of `cfg` always holds in a build of tests, or never does.
fn rust_constant(masked: &Masked, from: usize, to: usize) -> Option<bool> {
    let code = &masked.code[from..to];
    let Some(open) = code.find('(') else {
        return match code {
            "test" | "true" => Some(true),
            "false" => Some(false),
            _ => None,
        };
    };
    let parts = masked.places(from + open).into_iter();
    let mut parts = parts.map(|(from, to)| rust_constant(masked, from, to));
    match code[..open].trim() {
        "not" => parts.next()?.map(|b| !b),
        word @ ("all" | "any") => {
            // The value that settles it, whatever the other parts are.
            let settles = word == "any";
            let parts: Vec<_> = parts.collect();
            if parts.contains(&Some(settles)) {
                Some(settles)
            } else {
                (!parts.contains(&None)).then_some(!settles)
            }
        }
        _ => None,
    }
}

fn rust(masked: &Masked) -> Source {
    static ITEM: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?P<attrs>(?:#\s*\[[^\]]*\]\s*)*)(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?\b(?P<kind>fn|mod)\s+(?P<name>\w+)[^{};]*(?P<open>\{)")
            .expect("Rust items")
    });
    static ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"#\s*(!?)\s*\[\s*(?P<name>[\w:]+)\s*").expect("Rust attributes")
    });
    static IS_TEST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"#\s*\[\s*(?:\w+::)*test\b|#\s*\[\s*rstest\b").expect("Rust test attribute")
    });
    static ASSERT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(?:debug_)?assert\w*\s*!|\bpanic\s*!").expect("Rust asserts")
    });
    static SAYS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(?:debug_)?assert(_eq|_ne|)\s*!\s*[(\[{]").expect("Rust checks")
    });
    static RETURN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\breturn(?:\s+Ok\s*(?:::\s*<[^;{}]*>\s*)?\(\s*\(\s*\)\s*\))?\s*(?:;|\})")
            .expect("returns")
    });
    static ERROR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\bif\s+let\s+Err\s*\(\s*(?:\.\.|_?[a-z]\w*|_)\s*\)\s*=[^{};]*\{|\bErr\s*\(\s*(?:\.\.|_?[a-z]\w*|_)\s*\)\s*=>\s*[^\s]")
            .expect("Rust handlers")
    });

    let code = &masked.code;
    let mut found = Source {
        comments: masked.attributes(),
        ..Source::default()
    };

    // What the attributes from `from` to `to` do to the tests of `owner`.
    let marks = |owner: &str, from: usize, to: usize| -> Vec<Mark> {
        let mut marks = Vec::new();
        for attribute in ATTRIBUTE.captures_iter(&code[from..to]) {
            // `#![..]` is about the file, and `#[..]` about what follows it.
            if attribute[1].is_empty() == owner.is_empty() {
                continue;
            }
            let whole = attribute.get(0).expect("always there");
            let args = match code.as_bytes().get(from + whole.end()) {
                Some(b'(') => masked.places(from + whole.end()),
                _ => Vec::new(),
            };
            let holds = args
                .first()
                .and_then(|(from, to)| rust_constant(masked, *from, *to));
            let ignores = |(from, to): &(usize, usize)| code[*from..*to].starts_with("ignore");
            let (what, stops) = match &attribute["name"] {
                "ignore" => ("ignore", Some(true)),
                "cfg" => ("cfg", holds.map(|holds| !holds)),
                "cfg_attr" if args.iter().skip(1).any(ignores) => ("ignore", holds),
                // It passes by what would fail it.
                "should_panic" => ("should_panic", None),
                _ => continue,
            };
            if stops != Some(false) {
                marks.push(Mark {
                    owner: owner.to_owned(),
                    what: what.to_owned(),
                    line: line(code, from + whole.start()),
                    conditional: stops.is_none(),
                    told: stops.is_none(),
                });
            }
        }
        marks
    };
    let top = code.find(['{', ';']).unwrap_or(code.len());
    if let Some(at) = code[..top].find("#!") {
        found.marks.extend(marks("", at, top));
    }

    let mut groups: Vec<(usize, String)> = Vec::new();
    // Where the tests are, whose errors nobody has to hear of.
    let mut tested: Vec<(usize, usize)> = Vec::new();
    for item in ITEM.captures_iter(code) {
        let kind = item.name("kind").expect("always there").start();
        let open = item.name("open").expect("always there").start();
        let end = masked.close(open);
        groups.retain(|(end, _)| *end > kind);
        let mut name: Vec<&str> = groups.iter().map(|(_, g)| g.as_str()).collect();
        name.push(&item["name"]);
        let name = name.join("::");
        let attrs = item.name("attrs").expect("may be empty");
        if &item["kind"] == "mod" {
            found.marks.extend(marks(&name, attrs.start(), attrs.end()));
            let words = attrs
                .as_str()
                .split(|c: char| !c.is_alphanumeric() && c != '_');
            if words.clone().any(|w| w == "cfg") && words.clone().any(|w| w == "test") {
                tested.push((open, end));
            }
            groups.push((end, item["name"].to_owned()));
            continue;
        }
        if !IS_TEST.is_match(attrs.as_str()) {
            continue;
        }
        tested.push((open, end));
        found.marks.extend(marks(&name, attrs.start(), attrs.end()));
        if let Some(from) = masked.returns_early(open, &RETURN) {
            found.marks.push(Mark {
                owner: name.clone(),
                what: "return".to_owned(),
                line: line(code, from),
                conditional: false,
                told: false,
            });
        }
        let body = &code[open..end];
        let mut asserts = matches(&ASSERT, body);
        let mut checks = Vec::new();
        for said in SAYS.captures_iter(body) {
            let args = masked.places(open + said.get(0).expect("always there").end() - 1);
            let says = match (&said[1], &args[..]) {
                ("", [first, ..]) => Conditions {
                    masked,
                    lang: Lang::Rust,
                }
                .says(*first, true),
                (how, [(a, b), (c, d), ..]) => {
                    let text = |from: &usize, to: &usize| squeezed(&masked.plain[*from..*to]);
                    let (mut on, mut to) = (text(a, b), text(c, d));
                    if is_plain(&on) {
                        (on, to) = (to, on);
                    }
                    vec![Check::value(on, to, 4).turned(how == "_ne")]
                }
                _ => continue,
            };
            let says: Vec<_> = says.into_iter().filter_map(Check::settled).collect();
            asserts -= usize::from(are_idle(&says));
            checks.extend(says);
        }
        // Only `assert_eq!` counts as one that asks for a value.
        let exact = checks.iter().filter(|c| c.exact);
        let none = exact.clone().filter(|c| c.nothing()).count();
        let exact = exact.count();
        for attribute in ATTRIBUTE.captures_iter(attrs.as_str()) {
            if &attribute["name"] != "should_panic" {
                continue;
            }
            let at = attrs.start() + attribute.get(0).expect("always there").end();
            let to = match code.as_bytes()[at] {
                b'(' => masked.texts(at),
                _ => Vec::new(),
            };
            let how = ("should_panic", "panics");
            checks.push(if to.iter().all(|t| any_text(t)) {
                Check::loose(how.0, how.1, Vec::new())
            } else {
                Check::new(how.0, how.1, to, 2)
            });
        }
        found.tests.push(Test {
            name,
            line: line(code, open),
            asserts,
            exact,
            none,
            partial: exact,
            checks,
            within: Vec::new(),
            indirect: HELPER.is_match(body),
            code: squeezed(&masked.plain[open..end]),
        });
    }
    // Only what stops tests is asked for, and much else may be left out of a build.
    let tests = &found.tests;
    let on_any = |m: &Mark| m.owner.is_empty() || tests.iter().any(|t| m.is_on(&t.name));
    found.marks.retain(|m| !tests.is_empty() && on_any(m));
    let handlers = ERROR.find_iter(code).filter(|m| {
        !tested
            .iter()
            .any(|(from, to)| (*from..*to).contains(&m.start()))
    });
    found.handlers = handlers
        .map(|m| {
            masked.handler(
                m.start(),
                m.start() + m.as_str().trim_end().len() - 1,
                Quiet::Empty,
            )
        })
        .collect();
    found
}
