//! What a source file says about its tests, for the checks that compare two versions of it
//! (DESIGN.md §27.8 rules 11 and 14). Python is parsed (`python::reading`). The other languages
//! are read here by their brackets, with comments and strings taken out first.

use std::sync::LazyLock;

use regex::{Match, Regex};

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

/// What one assert says of one thing.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Check {
    /// The thing, as the text has it.
    pub on: String,
    /// Asserts of one kind differ only in what they expect.
    pub how: String,
    pub to: Vec<String>,
    /// How much it asks for, against others about the same thing.
    pub rank: u8,
    /// The text does not say whether it asks for less than one of a higher rank.
    pub doubt: bool,
}

/// From here on a rank asks for the whole value.
const WHOLE: u8 = 3;
/// How an assert is called that any error meets.
pub(super) const ANYTHING: &str = "any error";

impl Check {
    /// Whether this one, in the place of `old`, says less of the same thing, and whether the
    /// text shows it for sure.
    fn less(&self, old: &Self) -> Option<bool> {
        let same = !old.to.is_empty() && self.to == old.to;
        if self.rank < old.rank {
            if self.rank >= WHOLE && self.how == old.how && !self.to.is_empty() {
                // Of another value it asks for all. Two ways to be the same differ only for
                // values with parts.
                let parts = |t: &String| t.starts_with(['{', '[']);
                return same.then(|| !self.doubt && self.to.first().is_some_and(parts));
            }
            let fewer = self.how == old.how && self.to.len() < old.to.len();
            return Some(!self.doubt && (same || fewer || self.how == ANYTHING));
        }
        let open = |c: &Self| {
            c.to.iter()
                .map(|t| t.matches("expect.").count())
                .sum::<usize>()
        };
        (self.rank == old.rank && self.how == old.how && open(self) > open(old)).then_some(false)
    }
}

impl Test {
    /// Whether a check here says less than the one `old` had of the same thing, and whether that
    /// is sure.
    pub fn says_less(&self, old: &Self) -> Option<bool> {
        let without = |all: &[Check], those: &[Check]| {
            let mut left: Vec<Check> = all.to_vec();
            for c in those {
                let same =
                    |l: &Check| (&l.on, &l.how, &l.to, l.rank) == (&c.on, &c.how, &c.to, c.rank);
                if let Some(at) = left.iter().position(same) {
                    left.remove(at);
                }
            }
            left.sort_by_key(|c| std::cmp::Reverse(c.rank));
            left
        };
        let (was, now) = (
            without(&old.checks, &self.checks),
            without(&self.checks, &old.checks),
        );
        let mut found = None;
        for (i, check) in was.iter().enumerate() {
            let nth = was[..i].iter().filter(|c| c.on == check.on).count();
            let new = now.iter().filter(|c| c.on == check.on).nth(nth);
            found = found.max(new.and_then(|new| new.less(check)));
        }
        found
    }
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
}

impl Mark {
    /// What it is called on which test.
    pub fn key(&self) -> (&str, &str) {
        (&self.owner, &self.what)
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
    /// The first and the last line of each handler that lets every error pass in silence.
    pub swallowed: Vec<(usize, usize)>,
    /// The comments, and in Rust the lines with attributes, each with its line.
    pub comments: Vec<(usize, String)>,
}

impl Source {
    /// Read a file in `lang`, a name of `testfiles::language`. `None` when it does not parse.
    pub fn read(lang: &str, data: &[u8]) -> Option<Self> {
        if lang == "python" {
            return super::python::reading::read(data);
        }
        let text = std::str::from_utf8(data).ok()?;
        let masked = Masked::new(lang, text);
        let mut found = match lang {
            "js" => js(text, &masked),
            "go" => go(&masked),
            _ => rust(&masked),
        };
        found.comments.extend(masked.comments(text));
        Some(found)
    }
}

/// A text of the same length and lines, with spaces in the place of comments and of what is
/// inside strings. The quotes stay.
struct Masked {
    code: String,
    /// The same with its strings, and without its comments.
    plain: String,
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

    /// The end of the bracket that opens at `at`, after its closing one.
    fn close(&self, at: usize) -> usize {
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
    fn texts(&self, at: usize) -> Vec<String> {
        let places = self.places(at).into_iter();
        places
            .map(|(from, to)| squeezed(&self.plain[from..to]))
            .collect()
    }

    fn places(&self, at: usize) -> Vec<(usize, usize)> {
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

/// Whether a text is one plain value, which only itself is equal to.
fn js_plain(code: &str) -> bool {
    code.starts_with(['"', '\'', '`'])
        || matches!(code, "true" | "false" | "null" | "undefined" | "NaN")
        || code.replace('_', "").parse::<f64>().is_ok()
}

/// What an assert of JavaScript asks of `on`.
#[derive(Default)]
struct Asked {
    check: Option<Check>,
    exact: bool,
    none: bool,
    partial: bool,
}

/// `expect(on).name(to)`.
fn js_matcher(on: String, name: &str, not: bool, to: Vec<String>) -> Asked {
    let plain = to.first().is_some_and(|t| js_plain(t));
    let value = |rank: u8| if plain { 5 } else { rank };
    // The rank, whether it asks for one value, and what it is called.
    let (rank, exact, how) = match name {
        "toBe" => (value(5), true, "value"),
        "toStrictEqual" => (value(4), true, "value"),
        "toEqual" => (value(WHOLE), true, "value"),
        "toBeNull" | "toBeUndefined" | "toBeNaN" => (5, true, "value"),
        "toHaveBeenCalledWith"
        | "toBeCalledWith"
        | "toHaveBeenLastCalledWith"
        | "lastCalledWith"
        | "toHaveBeenNthCalledWith"
        | "nthCalledWith"
        | "toHaveBeenCalledExactlyOnceWith"
        | "toHaveReturnedWith"
        | "toHaveLastReturnedWith"
        | "toHaveNthReturnedWith" => (WHOLE, true, "called with"),
        "toHaveBeenCalledTimes" | "toBeCalledTimes" | "toHaveBeenCalledOnce" => (2, true, "called"),
        "toHaveBeenCalled" | "toBeCalled" => (1, false, "called"),
        "toHaveLength" => (2, true, "length"),
        "toMatchObject" => (2, false, "part"),
        "toHaveProperty" => (to.len().min(2) as u8, false, "property"),
        "toThrow" | "toThrowError" => (1 + u8::from(!to.is_empty()), false, "throws"),
        "toContain" | "toContainEqual" | "toMatch" => (2, false, "part"),
        "toBeDefined" | "toBeTruthy" | "toBeFalsy" => (1, false, "is there"),
        _ => return Asked::default(),
    };
    // `toEqual(expect.objectContaining({..}))` asks for a part, and `expect.anything()` for any.
    let open = exact && !to.is_empty() && to.iter().all(|t| t.starts_with("expect."));
    let any = |t: &String| t.starts_with("expect.any(") || t.starts_with("expect.anything(");
    let rank = match open {
        _ if not => 1,
        true if to.iter().all(any) => 1,
        true => 2,
        false => rank,
    };
    let to = match name {
        "toHaveBeenCalledOnce" => vec!["1".to_owned()],
        "toBeNull" => vec!["null".to_owned()],
        "toBeUndefined" => vec!["undefined".to_owned()],
        "toBeNaN" => vec!["NaN".to_owned()],
        _ => to,
    };
    Asked {
        partial: exact || name == "toMatchObject",
        exact: exact && !open && !not,
        none: !not && matches!(name, "toBeNull" | "toBeUndefined" | "toBeNaN"),
        check: Some(Check {
            on,
            how: if not {
                format!("not {how}")
            } else {
                how.to_owned()
            },
            to,
            rank,
            doubt: false,
        }),
    }
}

/// `assert.name(..)` of Node and Chai.
fn js_assert(name: &str, args: Vec<String>) -> Asked {
    let (rank, exact) = match name {
        "strictEqual" | "deepStrictEqual" => (4, true),
        // These two are strict as well when they come from `node:assert/strict`.
        "equal" | "deepEqual" => (WHOLE, true),
        "partialDeepStrictEqual" => (2, false),
        _ => return Asked::default(),
    };
    let mut args = args.into_iter();
    Asked {
        exact,
        none: false,
        partial: true,
        check: args.next().zip(args.next()).map(|(on, to)| Check {
            on,
            how: "value".to_owned(),
            to: vec![to],
            rank,
            doubt: rank == WHOLE,
        }),
    }
}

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
            r"\bcatch\s*(?:\([^()]*\)\s*)?\{\s*\}|\.\s*catch\s*\(\s*(?:\([^()]*\)|\w+)\s*=>\s*\{\s*\}\s*\)",
        )
        .expect("empty handlers")
    });
    static SKIPS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\b(?:t|ctx|context|this)\s*\.\s*skip\s*\(").expect("skips"));

    let code = &masked.code;
    let mut found = Source::default();
    // The groups that are open, each with its end.
    let mut groups: Vec<(usize, String)> = Vec::new();
    for call in CALL.captures_iter(code) {
        let word = &call["word"];
        let how = &call["how"];
        let rows = how.contains("each") || how.contains(".for");
        let mut open = call.name("open").expect("always there").start();
        // `each(rows)("name", ...)`: the name is in the second pair.
        if rows {
            let after = if code.as_bytes()[open] == b'`' {
                quoted(code.as_bytes(), open, true, false)
            } else {
                masked.close(open)
            };
            let Some(at) = code[after..].find(|c: char| !c.is_whitespace()) else {
                continue;
            };
            open = after + at;
        } else if how.contains("If") {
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
        let mut marks: Vec<&str> = [
            "skipIf", "runIf", "skip", "only", "todo", "fails", "failing",
        ]
        .into_iter()
        .filter(|m| how.split('.').any(|h| h.trim() == *m))
        .collect();
        if word.starts_with('x') {
            marks.push("skip");
        } else if word.starts_with('f') {
            marks.push("only");
        }
        found.marks.extend(marks.into_iter().map(|m| Mark {
            owner: name.clone(),
            what: m.to_owned(),
            line: at,
            conditional: m.ends_with("If"),
        }));
        let body = &code[open..end];
        if word.ends_with("it") || word.ends_with("test") {
            for skip in SKIPS.find_iter(body) {
                found.marks.push(Mark {
                    owner: name.clone(),
                    what: "skip()".to_owned(),
                    line: line(code, open + skip.start()),
                    conditional: true,
                });
            }
            let mut asked = Vec::new();
            let mut asserts = 0;
            for expect in EXPECT.find_iter(body) {
                asserts += 1;
                let on = open + expect.end() - 1;
                let after = masked.close(on).min(end);
                if let Some(said) = MATCHER.captures(&code[after..end]) {
                    let to = masked.texts(after + said[0].len() - 1);
                    let not = said["how"].contains("not");
                    let on = masked.texts(on).join(", ");
                    asked.push(js_matcher(on, &said["name"], not, to));
                }
            }
            for assert in ASSERT.captures_iter(body) {
                asserts += 1;
                let whole = assert.get(0).expect("always there");
                let args = masked.texts(open + whole.end() - 1);
                asked.push(js_assert(assert.get(1).map_or("", |n| n.as_str()), args));
            }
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
                checks: asked.into_iter().filter_map(|a| a.check).collect(),
                indirect: rows || HELPER.is_match(body),
                code: squeezed(&masked.plain[open..end]),
            });
        } else {
            groups.push((end, title));
        }
    }
    let span = |m: Match<'_>| (line(code, m.start()), line(code, m.end()));
    found.swallowed = CATCH.find_iter(code).map(span).collect();
    found
}

fn go(masked: &Masked) -> Source {
    static TEST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)^func\s+(Test\w*)\s*\(\s*(\w+)[^)]*\)\s*(\{)").expect("Go tests")
    });
    static ASSERT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b\w+\.(?:Error|Errorf|Fatal|Fatalf|Fail|FailNow)\s*\(|\b(?:assert|require)\.\w+\s*\(")
            .expect("Go asserts")
    });
    // `cmp.Diff` is one by the `!=` beside it.
    static EXACT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(?:assert|require)\.(?:Equal|EqualValues|Exactly|JSONEq)\w*\s*\(|!=|==|\breflect\.DeepEqual\s*\(|\b(?:slices|maps|bytes|cmp)\.Equal\s*\(")
            .expect("Go exact asserts")
    });
    static SAYS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\b(?:assert|require)\.(\w+)\s*\(").expect("Go checks"));
    static T: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:t|tb|b|f|\w+\.T\(\))$").expect("the test itself"));
    static SKIP: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\b\w+\.Skip(?:f|Now)?\s*\(").expect("Go skips"));
    static EMPTY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\bif\s+(?:[^{};\n]*;\s*)?err\s*!=\s*nil\s*\{\s*\}").expect("Go handlers")
    });

    let code = &masked.code;
    let mut found = Source::default();
    for test in TEST.captures_iter(code) {
        let open = test.get(3).expect("always there").start();
        let end = masked.close(open);
        let body = &code[open..end];
        let name = test[1].to_owned();
        for skip in SKIP.find_iter(body) {
            found.marks.push(Mark {
                owner: name.clone(),
                what: "Skip".to_owned(),
                line: line(code, open + skip.start()),
                conditional: masked.depth(open, open + skip.start()) > 1,
            });
        }
        let mut within = Vec::new();
        let mut checks = Vec::new();
        for said in SAYS.captures_iter(body) {
            let whole = said.get(0).expect("always there");
            let mut args = masked.texts(open + whole.end() - 1);
            if args.first().is_some_and(|t| T.is_match(t)) {
                args.remove(0);
            }
            let name = said[1].strip_suffix('f').unwrap_or(&said[1]);
            // The thing is the second of two values, and the first where it is an error.
            let (thing, rank, how) = match name {
                "Equal" | "Exactly" | "JSONEq" => (1, 4, "value"),
                "EqualValues" => (1, WHOLE, "value"),
                "ElementsMatch" | "InDelta" | "InEpsilon" => (1, 2, "value"),
                "EqualError" => (0, WHOLE, "error"),
                "ErrorIs" | "ErrorAs" | "ErrorContains" => (0, 2, "error"),
                "Error" => (0, 1, "error"),
                _ => continue,
            };
            if matches!(name, "InDelta" | "InEpsilon") {
                let delta = args.get(2).and_then(|d| d.parse().ok());
                within.push(delta.unwrap_or(f64::INFINITY));
            }
            args.truncate(if rank == 1 { 1 } else { 2 });
            if args.len() <= thing {
                continue;
            }
            checks.push(Check {
                on: args.remove(thing),
                how: how.to_owned(),
                to: args,
                rank,
                doubt: name == "EqualValues",
            });
        }
        let exact = matches(&EXACT, body);
        found.tests.push(Test {
            name,
            line: line(code, open),
            asserts: matches(&ASSERT, body),
            exact,
            none: 0,
            partial: exact,
            checks,
            within,
            indirect: HELPER.is_match(body),
            code: squeezed(&masked.plain[open..end]),
        });
    }
    let span = |m: Match<'_>| (line(code, m.start()), line(code, m.end()));
    found.swallowed = EMPTY.find_iter(code).map(span).collect();
    found
}

fn rust(masked: &Masked) -> Source {
    static ITEM: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:(?P<attrs>(?:#\s*\[[^\]]*\]\s*)+)(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn|\bmod)\s+(?P<name>\w+)[^{};]*(?P<open>\{)")
            .expect("Rust items")
    });
    static IS_TEST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"#\s*\[\s*(?:\w+::)*test\b|#\s*\[\s*rstest\b").expect("Rust test attribute")
    });
    static PANICS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"#\s*\[\s*should_panic\s*").expect("Rust panic attribute"));
    static IGNORE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"#\s*\[\s*ignore\b").expect("Rust ignore attribute"));
    static ASSERT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(?:debug_)?assert\w*\s*!|\bpanic\s*!").expect("Rust asserts")
    });
    static EXACT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\bassert_eq\s*!").expect("Rust exact asserts"));

    let code = &masked.code;
    let mut found = Source::default();
    let lines = (1..).zip(code.lines());
    let attributes = lines.filter(|(_, l)| l.trim_start().starts_with('#'));
    found.comments = attributes.map(|(at, l)| (at, l.to_owned())).collect();
    let mut groups: Vec<(usize, String)> = Vec::new();
    for item in ITEM.captures_iter(code) {
        let start = item.get(0).expect("always there").start();
        let open = item.name("open").expect("always there").start();
        let end = masked.close(open);
        groups.retain(|(end, _)| *end > start);
        let Some(attrs) = item.name("attrs") else {
            groups.push((end, item["name"].to_owned()));
            continue;
        };
        if !IS_TEST.is_match(attrs.as_str()) {
            continue;
        }
        let mut name: Vec<&str> = groups.iter().map(|(_, g)| g.as_str()).collect();
        name.push(&item["name"]);
        let name = name.join("::");
        for ignore in IGNORE.find_iter(attrs.as_str()) {
            found.marks.push(Mark {
                owner: name.clone(),
                what: "ignore".to_owned(),
                line: line(code, attrs.start() + ignore.start()),
                conditional: false,
            });
        }
        let panics = PANICS
            .find_iter(attrs.as_str())
            .map(|a| attrs.start() + a.end())
            .map(|at| match code.as_bytes()[at] {
                b'(' => masked.texts(at),
                _ => Vec::new(),
            });
        let body = &code[open..end];
        let exact = matches(&EXACT, body);
        found.tests.push(Test {
            name,
            line: line(code, open),
            asserts: matches(&ASSERT, body),
            exact,
            none: 0,
            partial: exact,
            checks: panics
                .map(|to| Check {
                    on: "should_panic".to_owned(),
                    how: "panics".to_owned(),
                    rank: 1 + u8::from(!to.is_empty()),
                    to,
                    doubt: false,
                })
                .collect(),
            within: Vec::new(),
            indirect: HELPER.is_match(body),
            code: squeezed(&masked.plain[open..end]),
        });
    }
    found
}
