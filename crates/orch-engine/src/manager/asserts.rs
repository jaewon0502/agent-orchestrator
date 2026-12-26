//! What an assert of a test asks for, and whether another asks for less of the same thing
//! (DESIGN.md §27.8 rule 14). Those of Python are read from its syntax tree (`python::reading`),
//! and these here from the text of the other languages.

use std::sync::LazyLock;

use regex::Regex;

use super::code_text::Masked;

/// What one assert says of one thing.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Check {
    /// The thing, as the text has it.
    pub on: String,
    /// Asserts of one kind differ only in what they expect.
    pub how: String,
    pub to: Vec<String>,
    /// It asks for the opposite.
    pub not: bool,
    /// How much it asks for, against others about the same thing.
    pub rank: u8,
    /// Whatever it expects, more than one value passes.
    pub loose: bool,
    /// The text does not say whether it asks for less than one of a higher rank.
    pub doubt: bool,
    /// It is counted among those that ask for one value.
    pub exact: bool,
    /// The difference it lets pass.
    pub within: f64,
}

/// From here on a rank asks for the whole value.
pub(super) const WHOLE: u8 = 3;
/// `on` is a value.
pub(super) const VALUE: &str = "value";
/// `on` is above or below one.
pub(super) const COMPARED: &str = "compared";
/// `on` was never called.
pub(super) const NO_CALLS: &str = "no calls";
/// Up to here a difference is one of rounding, as `pytest.approx` allows by itself.
pub(super) const ROUNDING: f64 = 1e-5;
/// `on` is the same as itself.
pub(super) const ITSELF: &str = "itself";
/// Something that only those know who wrote it.
const OWN: &str = "a matcher of its own";

/// What one assert asks for in the place of another.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Less {
    /// The same, more, or something else.
    No,
    /// Anything but what the other did.
    Turned,
    Perhaps,
    Surely,
}

impl Check {
    pub fn new(on: impl Into<String>, how: &str, to: Vec<String>, rank: u8) -> Self {
        Self {
            on: on.into(),
            how: how.to_owned(),
            to,
            rank,
            ..Self::default()
        }
    }

    /// `on` is `to`.
    pub fn value(on: impl Into<String>, to: impl Into<String>, rank: u8) -> Self {
        Self {
            exact: true,
            ..Self::new(on, VALUE, vec![to.into()], rank)
        }
    }

    /// Something of `on` that many values have.
    pub fn loose(on: impl Into<String>, how: &str, to: Vec<String>) -> Self {
        Self {
            loose: true,
            ..Self::new(on, how, to, 1)
        }
    }

    /// The opposite, if `not`. Any value but one passes then.
    pub fn turned(self, not: bool) -> Self {
        // A comparison and a plain condition say as much the other way round.
        if !not || self.how == COMPARED {
            return self;
        }
        Self {
            not: !self.not,
            rank: 1,
            loose: true,
            exact: false,
            ..self
        }
    }

    /// It asks that nothing is there. Work that makes something of it may ask for less then.
    pub fn nothing(&self) -> bool {
        let none = |t: &String| matches!(&**t, "None" | "null" | "undefined" | "NaN" | "nil");
        self.how == NO_CALLS || self.how == VALUE && !self.not && self.to.iter().all(none)
    }

    /// The same for one that compares a thing with itself, which says next to nothing, and
    /// `None` for one that only looks at plain values.
    pub fn settled(self) -> Option<Self> {
        if is_plain(&self.on) && self.to.iter().all(|t| is_plain(t)) {
            return None;
        }
        let itself = self.how == VALUE && !self.not && self.to == [self.on.as_str()];
        Some(if itself {
            Self::loose(self.on, ITSELF, self.to)
        } else {
            self
        })
    }

    /// Two calls may give two things, and all else is always the same as itself.
    fn is_idle(&self) -> bool {
        self.how == ITSELF && !self.on.contains('(')
    }

    /// What it asks for in the place of `old`.
    fn less(&self, old: &Self) -> Less {
        let same = !old.to.is_empty() && self.to == old.to;
        // A thing that is called now, or no longer, does something else.
        let calls = self.how == NO_CALLS || old.how == NO_CALLS;
        if calls || self.how == OWN && old.rank < WHOLE || self.how == "error" && old.nothing() {
            return Less::No;
        }
        if self.how == old.how && self.not != old.not && old.to.starts_with(&self.to) {
            return if old.exact && !self.exact && !old.nothing() {
                Less::Turned
            } else {
                Less::No
            };
        }
        if self.how == old.how && self.within > old.within {
            return if self.within.is_finite() && self.within > ROUNDING {
                Less::Surely
            } else {
                Less::Perhaps
            };
        }
        if self.rank < old.rank {
            if self.rank >= WHOLE && self.how == VALUE && old.how == VALUE {
                // Of another value it asks for all. Two ways to be the same differ only for
                // values with parts.
                let parts = self.to.iter().any(|t| t.starts_with(['{', '[']));
                return match (same, parts && !self.doubt) {
                    (false, _) => Less::No,
                    (true, false) => Less::Perhaps,
                    (true, true) => Less::Surely,
                };
            }
            let alike = self.how == old.how && self.not == old.not;
            let fewer = alike && self.to.len() < old.to.len();
            // Anything but one value says nothing sure of a part, but for an error that is there.
            let loose = self.loose && (!self.not || old.rank >= WHOLE || old.how == "error");
            return if (same || fewer || loose) && !self.doubt && !old.nothing() {
                Less::Surely
            } else {
                Less::Perhaps
            };
        }
        let open = |c: &Self| {
            let any = c.to.iter().map(|t| t.matches("expect.").count());
            any.sum::<usize>()
        };
        let alike = self.how == old.how;
        if self.rank == old.rank
            && (alike && open(self) > open(old) || !alike && old.exact && !self.exact)
        {
            return Less::Perhaps;
        }
        Less::No
    }
}

/// What the checks `now` of a test ask for in the place of those it had, and how many of these
/// asked for one value and still do, in words that are not counted as exact.
pub(super) fn less(now: &[Check], old: &[Check]) -> (Less, usize) {
    let without = |all: &[Check], those: &[Check]| {
        let mut left: Vec<Check> = all.to_vec();
        for c in those {
            if let Some(at) = left.iter().position(|l| l == c) {
                left.remove(at);
            }
        }
        left.sort_by_key(|c| std::cmp::Reverse(c.rank));
        left
    };
    let (was, now) = (without(old, now), without(now, old));
    let mut left: Vec<&Check> = now.iter().collect();
    let (mut found, mut good) = (Less::No, 0);
    for old in &was {
        // One that expects the same stands for it before a stronger one that expects another.
        let same = |c: &&Check| c.on == old.on && c.how != COMPARED && c.to == old.to;
        let same = left.iter().position(same).filter(|_| !old.to.is_empty());
        let Some(at) = same.or_else(|| left.iter().position(|c| c.on == old.on)) else {
            continue;
        };
        let new = left.remove(at);
        let mut less = new.less(old);
        // Of several about one thing, at several times, the text does not say which is which.
        let of_it = |all: &[Check], rank: u8| {
            let of_it = all.iter().filter(|c| c.on == old.on && c.rank >= rank);
            of_it.count()
        };
        let unsure =
            of_it(&was, 0) > 1 && of_it(&now, WHOLE) > 0 && new.to != old.to && new.how != old.how;
        if less == Less::Surely && (unsure || made_up(new, old, &left)) {
            less = Less::Perhaps;
        }
        if old.exact && !new.exact && less <= Less::Turned && new.to == old.to && new.how == old.how
        {
            good += 1;
        }
        found = found.max(less);
    }
    (found, good)
}

/// Whether an assert with these checks, after [`Check::settled`], asks for nothing.
pub(super) fn are_idle(checks: &[Check]) -> bool {
    checks.iter().all(Check::is_idle)
}

/// Whether others of a test may say what `new` no longer does.
fn made_up(new: &Check, old: &Check, others: &[&Check]) -> bool {
    static MESSAGE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\.(?:value|exception|message|Error\(\))").expect("messages"));
    others.iter().any(|c| {
        if matches!(&*old.how, "throws" | "error") || old.on == "raises" {
            return old.to.iter().any(|t| c.to.contains(t)) || MESSAGE.is_match(&c.on);
        }
        let part = c.on.strip_prefix(old.on.as_str());
        let part = part.is_some_and(|rest| rest.starts_with(['.', '[', '?']));
        let whole = c.on == old.on && c.rank >= WHOLE && c.less(old) == Less::No;
        whole || part && c.exact && new.to != old.to
    })
}

/// Whether a text is one plain value, which only itself is equal to.
pub(super) fn is_plain(code: &str) -> bool {
    let quoted = |q: char| {
        let inside = code.strip_prefix(q).and_then(|c| c.strip_suffix(q));
        inside.is_some_and(|c| !c.contains(q))
    };
    ['"', '\'', '`'].into_iter().any(quoted)
        || matches!(
            code,
            "true" | "false" | "True" | "False" | "null" | "undefined" | "NaN" | "None" | "nil"
        )
        || code.replace('_', "").parse::<f64>().is_ok()
}

/// Whether every text has what this one, or this pattern, asks for.
pub(super) fn any_text(said: &str) -> bool {
    let said = said.rsplit_once('=').map_or(said, |(_, text)| text).trim();
    let said = said.trim_start_matches(['r', 'f', 'b']);
    matches!(
        said.trim_matches(['"', '\'', '`', '/']),
        "" | ".*" | "^" | "(?:)" | "^.*$" | "[\\s\\S]*"
    )
}

/// The checks of one that asks for any of several things.
pub(super) fn either(all: Vec<Check>, doubt: bool) -> Vec<Check> {
    let mut found: Vec<Check> = Vec::new();
    for c in all {
        if found.iter().all(|f| f.on != c.on) {
            found.push(Check {
                exact: doubt && c.exact,
                doubt,
                ..Check::loose(c.on, "one of several", Vec::new())
            });
        }
    }
    found
}

/// The languages whose asserts are read from their text.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Lang {
    Js,
    Go,
    Rust,
}

/// Reads the conditions of a text.
#[derive(Clone, Copy)]
pub(super) struct Conditions<'a> {
    pub masked: &'a Masked,
    pub lang: Lang,
}

type Span = (usize, usize);

impl Conditions<'_> {
    fn code(&self, (from, to): Span) -> &str {
        &self.masked.code[from..to]
    }

    fn trimmed(&self, (from, to): Span) -> Span {
        let code = self.code((from, to));
        let start = from + code.len() - code.trim_start().len();
        (start, start + code.trim().len())
    }

    fn text(&self, (from, to): Span) -> String {
        super::code_text::squeezed(&self.masked.plain[from..to])
    }

    /// Where one of `signs` stands between spaces and in no bracket: the sign, and what is on its
    /// sides.
    fn split(&self, span: Span, signs: &[&'static str]) -> Option<(&'static str, Span, Span)> {
        let code = self.code(span);
        let bytes = code.as_bytes();
        let mut depth = 0usize;
        for (i, b) in bytes.iter().enumerate() {
            match b {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth = depth.saturating_sub(1),
                b if depth == 0 && b.is_ascii_whitespace() => {
                    let ends = |s: &&str| {
                        code[i + 1..].starts_with(s)
                            && bytes
                                .get(i + 1 + s.len())
                                .is_some_and(u8::is_ascii_whitespace)
                    };
                    if let Some(sign) = signs.iter().find(|s| ends(s)) {
                        let (at, after) = (span.0 + i, span.0 + i + 1 + sign.len());
                        return Some((sign, (span.0, at), (after, span.1)));
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// What the condition says when it is `holds`, if that is more than whether it is true.
    pub fn known(&self, span: Span, holds: bool) -> Option<Vec<Check>> {
        let span = self.trimmed(span);
        let code = self.code(span);
        if code.starts_with('(') && self.masked.close(span.0) == span.1 {
            return self.known((span.0 + 1, span.1 - 1), holds);
        }
        for (sign, all) in [("||", !holds), ("&&", holds)] {
            if let Some((_, left, right)) = self.split(span, &[sign]) {
                let both = [self.says(left, holds), self.says(right, holds)].concat();
                // Two errors of Go may both be right, so that is for the judge.
                let doubt = self.lang == Lang::Go;
                return Some(if all { both } else { either(both, doubt) });
            }
        }
        const SIGNS: [&str; 10] = [
            "===",
            "!==",
            "==",
            "!=",
            "<=",
            ">=",
            "<",
            ">",
            "instanceof",
            "in",
        ];
        if let Some((sign, left, right)) = self.split(span, &SIGNS) {
            let (mut on, mut to) = (self.text(left), self.text(right));
            if sign == "in" {
                return Some(vec![Check::new(to, "part", vec![on], 2).turned(!holds)]);
            }
            if is_plain(&on) {
                (on, to) = (to, on);
            }
            return Some(vec![match sign {
                "instanceof" => Check::loose(on, "kind", vec![to]).turned(!holds),
                "===" | "!==" | "==" | "!=" => {
                    let rank = if self.lang == Lang::Js { 5 } else { 4 };
                    Check::value(on, to, rank).turned(sign.starts_with('!') == holds)
                }
                _ => Check::loose(on, COMPARED, vec![sign.to_owned(), to]),
            }]);
        }
        if code.starts_with('!') {
            return self.known((span.0 + 1, span.1), !holds);
        }
        self.call(span).map(|c| vec![c.turned(!holds)])
    }

    /// The same, with the condition itself where nothing more is known of it.
    pub fn says(&self, span: Span, holds: bool) -> Vec<Check> {
        if let Some(known) = self.known(span, holds) {
            return known;
        }
        let (from, to) = self.trimmed(span);
        if self.code((from, to)).starts_with('!') {
            return self.says((from + 1, to), !holds);
        }
        let on = self.text((from, to));
        vec![if self.lang == Lang::Js {
            Check::loose(on, "is there", Vec::new()).turned(!holds)
        } else {
            Check {
                exact: false,
                ..Check::value(on, holds.to_string(), 4)
            }
        }]
    }

    /// A call that is known to ask something of a thing.
    fn call(&self, span: Span) -> Option<Check> {
        static CALL: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?s)^(?P<on>.*?)(?P<name>[A-Za-z_]\w*)\s*(?P<bang>!?)\s*$").expect("calls")
        });
        let code = self.code(span);
        // The bracket that ends it opens after its name.
        let open = (span.0..span.1).find(|at| {
            self.masked.code.as_bytes()[*at] == b'(' && self.masked.close(*at) == span.1
        })?;
        let head = CALL.captures(&code[..open - span.0])?;
        let on = head["on"].trim_end();
        let on = on.strip_suffix('.').unwrap_or(on);
        let of = self.text((span.0, span.0 + on.len()));
        let args = self.masked.texts(open);
        let arg = |i: usize| args.get(i).cloned();
        let part = |on: String, what: String| {
            if any_text(&what) {
                Check::loose(on, "part", Vec::new())
            } else {
                Check::new(on, "part", vec![what], 2)
            }
        };
        match (self.lang, &head["name"]) {
            (Lang::Go, "DeepEqual") if of == "reflect" => Some(Check::value(arg(0)?, arg(1)?, 4)),
            (Lang::Go, "Equal") if ["slices", "maps", "bytes", "cmp"].contains(&&*of) => {
                Some(Check::value(arg(0)?, arg(1)?, 4))
            }
            (Lang::Go, "Is") if of == "errors" => Some(Check {
                exact: true,
                ..Check::new(arg(0)?, "error", vec![arg(1)?], 4)
            }),
            (Lang::Go, "As") if of == "errors" => {
                Some(Check::new(arg(0)?, "error", vec![arg(1)?], 2))
            }
            (Lang::Go, "Contains" | "HasPrefix" | "HasSuffix")
                if of == "strings" || of == "slices" || of == "bytes" =>
            {
                Some(part(arg(0)?, arg(1)?))
            }
            (Lang::Js, "isArray") if of == "Array" => Some(Check::loose(arg(0)?, "kind", vec![])),
            (Lang::Js, "includes" | "startsWith" | "endsWith") if !of.is_empty() => {
                Some(part(of, arg(0)?))
            }
            // Another pattern is another expectation.
            (Lang::Rust, "matches") if &head["bang"] == "!" => {
                let what = args.get(1..)?.join(", ");
                Some(Check::loose(arg(0)?, "matches", vec![what]))
            }
            _ if self.lang != Lang::Rust || of.is_empty() || !on.len().lt(&code.len()) => None,
            (_, name @ ("is_none" | "is_some")) => Some(
                Check {
                    exact: false,
                    ..Check::value(of, "None", 4)
                }
                .turned(name == "is_some"),
            ),
            (_, name @ ("is_ok" | "is_err")) => {
                Some(Check::loose(of, "is ok", Vec::new()).turned(name == "is_err"))
            }
            (_, "is_empty") => Some(Check {
                exact: false,
                ..Check::value(format!("{of}.len()"), "0", 4)
            }),
            (_, "contains" | "starts_with" | "ends_with" | "contains_key") => {
                Some(part(of, arg(0)?))
            }
            _ => None,
        }
    }
}

/// What an assert of JavaScript asks for.
#[derive(Default)]
pub(super) struct Asked {
    pub checks: Vec<Check>,
    pub exact: bool,
    pub none: bool,
    /// It asks for one value, for a part of one, or for any but one.
    pub partial: bool,
    /// It asks for nothing at all.
    pub idle: bool,
}

impl Asked {
    fn of(checks: Vec<Check>) -> Self {
        let checks: Vec<_> = checks.into_iter().filter_map(Check::settled).collect();
        Self {
            exact: checks.iter().any(|c| c.exact),
            none: checks.iter().any(|c| c.exact && c.nothing()),
            partial: checks.iter().any(|c| c.exact || c.how == VALUE),
            idle: are_idle(&checks),
            checks,
        }
    }
}

/// `expect(on).name(to)`, with the places of `on` when it is one thing.
pub(super) fn js_matcher(
    conditions: &Conditions<'_>,
    of: &[Span],
    name: &str,
    not: bool,
    to: Vec<String>,
) -> Asked {
    let text = of.iter().map(|span| conditions.text(*span));
    let on = text.collect::<Vec<_>>().join(", ");
    // `expect(a > b).toBe(true)` asks for what the condition says.
    let holds = match (name, to.first().map(String::as_str)) {
        ("toBe" | "toEqual" | "toStrictEqual", Some("true")) | ("toBeTruthy", None) => Some(true),
        ("toBe" | "toEqual" | "toStrictEqual", Some("false")) | ("toBeFalsy", None) => Some(false),
        _ => None,
    };
    if let (Some(holds), [span]) = (holds, of)
        && let Some(known) = conditions.known(*span, holds != not)
    {
        return Asked::of(known);
    }
    let plain = to.first().is_some_and(|t| is_plain(t));
    let whole = |rank: u8| {
        let to = to.first().cloned().unwrap_or_default();
        Check::value(on.clone(), to, if plain { 5 } else { rank })
    };
    let is = |to: &str| Check::value(on.clone(), to, 5);
    let new = |how: &str, rank: u8| Check::new(on.clone(), how, to.clone(), rank);
    let loose = |how: &str| Check::loose(on.clone(), how, to.clone());
    let call = |rank: u8| Check {
        exact: true,
        ..new("called with", rank)
    };
    let calls = |n: &str| Check {
        exact: true,
        ..Check::new(on.clone(), "called", vec![n.to_owned()], 2)
    };
    let none = || Check {
        exact: true,
        ..Check::new(on.clone(), NO_CALLS, Vec::new(), 5)
    };
    // `expect.anything()` is any value, and `expect.objectContaining({..})` one with a part.
    let any = |t: &String| t.starts_with("expect.any(") || t.starts_with("expect.anything(");
    let part = to.first().filter(|_| to.len() == 1).and_then(|t| {
        t.strip_prefix("expect.objectContaining(")
            .or_else(|| t.strip_prefix("expect.arrayContaining("))?
            .strip_suffix(')')
    });
    let open = !to.is_empty() && to.iter().all(|t| t.starts_with("expect."));
    let nothing_said = |t: &String| any_text(t) || t == "{}" || t == "[]";
    let check = match name {
        "toBe" | "toStrictEqual" | "toEqual" if to.iter().all(any) && !to.is_empty() => {
            loose("is there")
        }
        "toBe" | "toStrictEqual" | "toEqual" if open => match part {
            Some(part) => Check::new(on.clone(), "part", vec![part.to_owned()], 2),
            None => new("part", 2),
        },
        "toBe" => whole(5),
        "toStrictEqual" => whole(4),
        "toEqual" => whole(WHOLE),
        "toMatchInlineSnapshot" if !to.is_empty() => Check {
            rank: WHOLE,
            ..whole(WHOLE)
        },
        "toBeNull" => is("null"),
        "toBeUndefined" => is("undefined"),
        "toBeNaN" => is("NaN"),
        "toBeCloseTo" => {
            let digits = to.get(1).map_or(Ok(2.0), |d| d.parse());
            Check {
                exact: false,
                within: digits.map_or(f64::INFINITY, super::code_text::half_of_digit),
                ..whole(WHOLE)
            }
        }
        // `once` is one thing more that it asks for.
        "toHaveBeenCalledExactlyOnceWith" => {
            let mut check = call(5);
            check.to.push("once".to_owned());
            check
        }
        "toHaveBeenLastCalledWith"
        | "lastCalledWith"
        | "toHaveBeenNthCalledWith"
        | "nthCalledWith" => call(4),
        "toHaveBeenCalledWith" | "toBeCalledWith" => call(WHOLE),
        "toHaveLastReturnedWith" | "toHaveNthReturnedWith" => Check {
            exact: true,
            ..new("returned with", 4)
        },
        "toHaveReturnedWith" => Check {
            exact: true,
            ..new("returned with", WHOLE)
        },
        "toHaveBeenCalledTimes" | "toBeCalledTimes" if to == ["0"] && !not => none(),
        "toHaveBeenCalledTimes" | "toBeCalledTimes" => calls(&to.join(", ")),
        "toHaveBeenCalledOnce" => calls("1"),
        "toHaveBeenCalled" | "toBeCalled" if not => {
            return Asked::of(vec![none()]);
        }
        "toHaveBeenCalled" | "toBeCalled" => loose("called"),
        "toHaveLength" => Check {
            exact: true,
            ..new("length", 2)
        },
        "toThrow" | "toThrowError" if to.iter().all(|t| any(t) || any_text(t) || t == "Error") => {
            Check::loose(on.clone(), "throws", Vec::new())
        }
        "toThrow" | "toThrowError" => new("throws", 2),
        "toHaveProperty" if to.len() < 2 => loose("property"),
        "toHaveProperty" => new("property", 2),
        "toMatchObject" | "toContain" | "toContainEqual" | "toMatch"
            if to.iter().all(nothing_said) =>
        {
            Check::loose(on.clone(), "part", Vec::new())
        }
        "toMatchObject" | "toContain" | "toContainEqual" | "toMatch" => new("part", 2),
        "toBeGreaterThan" | "toBeGreaterThanOrEqual" | "toBeLessThan" | "toBeLessThanOrEqual" => {
            loose(COMPARED)
        }
        "toBeDefined" | "toBeTruthy" => Check::loose(on.clone(), "is there", Vec::new()),
        "toBeFalsy" => Check::loose(on.clone(), "is there", Vec::new()).turned(true),
        "toBeInstanceOf" | "toBeTypeOf" => loose("kind"),
        "toSatisfy" | "toBeOneOf" => loose("one of several"),
        _ => Check {
            doubt: true,
            loose: false,
            ..Check::loose(on.clone(), OWN, Vec::new())
        },
    };
    let own = check.how == OWN;
    // A call that was not made is as much as one that was.
    let kept = not && matches!(&*check.how, "called with" | "returned with");
    let exact = check.exact;
    let mut check = check.turned(not);
    check.exact |= kept;
    let mut asked = Asked::of(vec![check]);
    asked.partial = !own && (exact || name == "toMatchObject" || asked.partial);
    asked
}

/// `assert.name(..)` of Node and Chai.
pub(super) fn js_assert(conditions: &Conditions<'_>, name: &str, open: usize) -> Asked {
    let masked = conditions.masked;
    let places = masked.places(open);
    let args = masked.texts(open);
    let [first, ..] = &places[..] else {
        return Asked::default();
    };
    if matches!(name, "" | "ok" | "isOk" | "isTrue") {
        return Asked::of(conditions.says(*first, true));
    }
    if matches!(name, "notOk" | "isNotOk" | "isFalse") {
        return Asked::of(conditions.says(*first, false));
    }
    let on = args[0].clone();
    if matches!(name, "throws" | "rejects") {
        let to = args.get(1).filter(|t| !any_text(t) && *t != "Error");
        return Asked::of(vec![match to {
            Some(to) => Check::new(on, "throws", vec![to.clone()], 2),
            None => Check::loose(on, "throws", Vec::new()),
        }]);
    }
    let Some(to) = args.get(1) else {
        return Asked::default();
    };
    // `equal` and `deepEqual` are strict as well when they come from `node:assert/strict`.
    let value = |rank: u8| Check {
        doubt: rank == WHOLE,
        ..Check::value(on.clone(), to.clone(), rank)
    };
    let mut asked = Asked::of(vec![match name {
        "strictEqual" | "deepStrictEqual" => value(4),
        "equal" | "deepEqual" => value(WHOLE),
        "notStrictEqual" | "notDeepStrictEqual" | "notEqual" | "notDeepEqual" => {
            let turned = value(4).turned(true);
            Check {
                doubt: false,
                ..turned
            }
        }
        "partialDeepStrictEqual" | "match" | "include" => {
            Check::new(on.clone(), "part", vec![to.clone()], 2)
        }
        _ => return Asked::default(),
    }]);
    asked.partial |= name == "partialDeepStrictEqual";
    asked
}

/// What `assert.name(t, ..)` of testify asks for, with the places of what stands after `t`.
pub(super) fn testify(conditions: &Conditions<'_>, name: &str, of: &[Span]) -> Vec<Check> {
    let args: Vec<String> = of.iter().map(|span| conditions.text(*span)).collect();
    let Some(first) = args.first().cloned() else {
        return Vec::new();
    };
    let name = name.strip_suffix('f').unwrap_or(name);
    let exact = |check: Check| Check {
        exact: true,
        ..check
    };
    match name {
        "NoError" | "Nil" => return vec![Check::value(first, "nil", 4)],
        "Error" | "NotNil" => return vec![Check::value(first, "nil", 4).turned(true)],
        "True" => return conditions.says(of[0], true),
        "False" => return conditions.says(of[0], false),
        "Zero" => return vec![Check::value(first, "0", 4)],
        "NotZero" => return vec![Check::value(first, "0", 4).turned(true)],
        "Empty" => return vec![Check::value(format!("len({first})"), "0", 4)],
        "NotEmpty" => return vec![Check::value(format!("len({first})"), "0", 4).turned(true)],
        "Positive" => return vec![Check::loose(first, COMPARED, vec![">".into(), "0".into()])],
        "Negative" => return vec![Check::loose(first, COMPARED, vec!["<".into(), "0".into()])],
        _ => {}
    }
    let Some(second) = args.get(1).cloned() else {
        return Vec::new();
    };
    // The thing is the second of two values, and the first where it is an error.
    let (to, on) = if is_plain(&second) && !is_plain(&first) {
        (second.clone(), first.clone())
    } else {
        (first.clone(), second.clone())
    };
    let part = |on: String, what: String| {
        if any_text(&what) {
            Check::loose(on, "part", Vec::new())
        } else {
            Check::new(on, "part", vec![what], 2)
        }
    };
    vec![match name {
        "Equal" | "Exactly" | "JSONEq" | "YAMLEq" => Check::value(on, to, 4),
        "EqualValues" => Check {
            doubt: true,
            ..Check::value(on, to, WHOLE)
        },
        "NotEqual" | "NotEqualValues" => Check::value(on, to, 4).turned(true),
        "Len" => Check::value(format!("len({first})"), second, 4),
        "ElementsMatch" => Check::new(on, VALUE, vec![to], 2),
        "InDelta" | "InEpsilon" => Check {
            exact: false,
            within: args
                .get(2)
                .and_then(|d| d.parse().ok())
                .unwrap_or(f64::INFINITY),
            ..Check::value(on, to, WHOLE)
        },
        "ErrorIs" => exact(Check::new(first, "error", vec![second], 4)),
        "EqualError" => exact(Check::new(first, "error", vec![second], WHOLE)),
        "ErrorContains" if any_text(&second) => Check::value(first, "nil", 4).turned(true),
        "ErrorAs" | "ErrorContains" => Check::new(first, "error", vec![second], 2),
        "Contains" => part(first, second),
        "NotContains" => part(first, second).turned(true),
        "Regexp" => part(second, first),
        "Greater" | "GreaterOrEqual" | "Less" | "LessOrEqual" => {
            let sign = match name {
                "Greater" => ">",
                "GreaterOrEqual" => ">=",
                "Less" => "<",
                _ => "<=",
            };
            Check::loose(first, COMPARED, vec![sign.to_owned(), second])
        }
        "IsType" | "Implements" => Check::loose(second, "kind", vec![first]),
        _ => return Vec::new(),
    }]
}
