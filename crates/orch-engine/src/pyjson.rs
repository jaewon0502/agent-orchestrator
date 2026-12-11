//! `json.loads` as the reference calls it on a card file: Python's scanner, with an
//! `object_pairs_hook` that refuses a repeated key and a `parse_constant` that refuses `NaN`
//! and the infinities.
//!
//! What it keeps from Python: which texts parse, the order the checks run in (a repeated key
//! is found when its object closes, so an earlier syntax error wins), arbitrary integers (a
//! literal of more than 4300 digits is refused, as Python's `int` does), floats rounded the
//! same way (`1e400` is infinity), and objects in key order.
//!
//! Two deliberate differences. A lone surrogate escape (`"\ud800"`) is refused: Rust text
//! cannot hold one, and the reference only gets as far as storing it before SQLite refuses
//! it. Nesting deeper than [`MAX_DEPTH`] is refused, where the reference raises
//! `RecursionError`.
//!
//! Error wording follows Python 3.13 and later, which names a trailing comma; 3.12 reports
//! the closing bracket after it instead.

/// Deepest nesting accepted (the reference's recursion limit is near 1000).
pub(crate) const MAX_DEPTH: usize = 500;
/// Python's `sys.get_int_max_str_digits()` default.
pub(crate) const INT_MAX_DIGITS: usize = 4300;

/// A JSON integer as Python keeps it: any size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PyInt {
    neg: bool,
    /// Decimal digits, no leading zero unless the value is zero.
    digits: String,
}

impl PyInt {
    #[must_use]
    pub(crate) fn is_zero(&self) -> bool {
        self.digits == "0"
    }

    /// The value, saturated to `i64`. Sign and zero survive, so every range check the
    /// reference makes gives the same answer on the saturated value.
    #[must_use]
    pub(crate) fn saturating_i64(&self) -> i64 {
        let text = if self.neg {
            format!("-{}", self.digits)
        } else {
            self.digits.clone()
        };
        text.parse::<i64>()
            .unwrap_or(if self.neg { i64::MIN } else { i64::MAX })
    }

    /// `float(int)`: correctly rounded; `None` where Python raises `OverflowError`.
    #[must_use]
    pub(crate) fn to_f64(&self) -> Option<f64> {
        let v: f64 = self.digits.parse().ok()?;
        v.is_finite().then_some(if self.neg { -v } else { v })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Json {
    Null,
    Bool(bool),
    Int(PyInt),
    Float(f64),
    Str(String),
    Array(Vec<Json>),
    /// Pairs in the order they were written.
    Object(Vec<(String, Json)>),
}

impl Json {
    /// Python's truth value of the decoded object.
    #[must_use]
    pub(crate) fn truthy(&self) -> bool {
        match self {
            Self::Null => false,
            Self::Bool(b) => *b,
            Self::Int(i) => !i.is_zero(),
            Self::Float(f) => *f != 0.0,
            Self::Str(s) => !s.is_empty(),
            Self::Array(a) => !a.is_empty(),
            Self::Object(o) => !o.is_empty(),
        }
    }

    /// `dict.get(key)` on an object.
    #[must_use]
    pub(crate) fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Self::Object(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
}

/// Why a text is not a card file's JSON. `at` is a character offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum JsonError {
    Syntax {
        what: &'static str,
        at: usize,
    },
    /// The hook's refusal: a key written twice in one object.
    DuplicateKey(String),
    /// `NaN`, `Infinity` or `-Infinity`.
    Constant(&'static str),
    /// An integer literal longer than [`INT_MAX_DIGITS`].
    IntTooLong,
    LoneSurrogate {
        at: usize,
    },
    TooDeep {
        at: usize,
    },
}

impl std::fmt::Display for JsonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Syntax { what, at } => write!(f, "{what} (char {at})"),
            Self::DuplicateKey(k) => write!(f, "duplicate key {k:?}"),
            Self::Constant(c) => write!(f, "{c} is not allowed"),
            Self::IntTooLong => write!(f, "integer of more than {INT_MAX_DIGITS} digits"),
            Self::LoneSurrogate { at } => write!(f, "lone surrogate escape (char {at})"),
            Self::TooDeep { at } => write!(f, "nested too deeply (char {at})"),
        }
    }
}

struct Scanner {
    s: Vec<char>,
}

type R<T> = Result<T, JsonError>;

fn syntax(what: &'static str, at: usize) -> JsonError {
    JsonError::Syntax { what, at }
}

impl Scanner {
    fn at(&self, i: usize) -> Option<char> {
        self.s.get(i).copied()
    }

    fn ws(&self, mut i: usize) -> usize {
        while matches!(self.at(i), Some(' ' | '\t' | '\n' | '\r')) {
            i += 1;
        }
        i
    }

    fn word(&self, i: usize, w: &str) -> bool {
        w.chars()
            .enumerate()
            .all(|(k, c)| self.at(i + k) == Some(c))
    }

    /// `scan_once`: `Ok(None)` is the reference's `StopIteration` (no value starts here).
    fn value(&self, i: usize, depth: usize) -> R<Option<(Json, usize)>> {
        let Some(c) = self.at(i) else {
            return Ok(None);
        };
        let out = match c {
            '"' => {
                let (s, end) = self.string(i + 1)?;
                (Json::Str(s), end)
            }
            '{' => self.object(i + 1, depth + 1)?,
            '[' => self.array(i + 1, depth + 1)?,
            'n' if self.word(i, "null") => (Json::Null, i + 4),
            't' if self.word(i, "true") => (Json::Bool(true), i + 4),
            'f' if self.word(i, "false") => (Json::Bool(false), i + 5),
            'N' if self.word(i, "NaN") => return Err(JsonError::Constant("NaN")),
            'I' if self.word(i, "Infinity") => return Err(JsonError::Constant("Infinity")),
            '-' if self.word(i + 1, "Infinity") => {
                return Err(JsonError::Constant("-Infinity"));
            }
            _ => return self.number(i),
        };
        Ok(Some(out))
    }

    fn digits(&self, mut i: usize) -> usize {
        while matches!(self.at(i), Some('0'..='9')) {
            i += 1;
        }
        i
    }

    fn number(&self, start: usize) -> R<Option<(Json, usize)>> {
        let mut i = start;
        let neg = self.at(i) == Some('-');
        if neg {
            i += 1;
        }
        match self.at(i) {
            Some('1'..='9') => i = self.digits(i + 1),
            Some('0') => i += 1,
            _ => return Ok(None),
        }
        let int_end = i;
        let mut float = false;
        if self.at(i) == Some('.') && matches!(self.at(i + 1), Some('0'..='9')) {
            i = self.digits(i + 1);
            float = true;
        }
        if matches!(self.at(i), Some('e' | 'E')) {
            let e_start = i;
            let mut j = i + 1;
            if matches!(self.at(j), Some('+' | '-')) {
                j += 1;
            }
            let k = self.digits(j);
            if k > j {
                i = k;
                float = true;
            } else {
                i = e_start;
            }
        }
        let text: String = self.s[start..i].iter().collect();
        if float {
            let v: f64 = text.parse().map_err(|_| syntax("Expecting value", start))?;
            return Ok(Some((Json::Float(v), i)));
        }
        let digits: String = self.s[start + usize::from(neg)..int_end].iter().collect();
        if digits.len() > INT_MAX_DIGITS {
            return Err(JsonError::IntTooLong);
        }
        Ok(Some((Json::Int(PyInt { neg, digits }), i)))
    }

    fn hex4(&self, i: usize) -> Option<u32> {
        let mut v = 0;
        for k in 0..4 {
            v = v * 16 + self.at(i + k)?.to_digit(16)?;
        }
        Some(v)
    }

    /// `scanstring`, strict: `i` is just past the opening quote.
    fn string(&self, i: usize) -> R<(String, usize)> {
        let begin = i.saturating_sub(1);
        let mut out = String::new();
        let mut i = i;
        loop {
            let Some(c) = self.at(i) else {
                return Err(syntax("Unterminated string starting at", begin));
            };
            match c {
                '"' => return Ok((out, i + 1)),
                '\\' => {
                    let Some(e) = self.at(i + 1) else {
                        return Err(syntax("Unterminated string starting at", begin));
                    };
                    if e != 'u' {
                        out.push(match e {
                            '"' => '"',
                            '\\' => '\\',
                            '/' => '/',
                            'b' => '\x08',
                            'f' => '\x0c',
                            'n' => '\n',
                            'r' => '\r',
                            't' => '\t',
                            _ => return Err(syntax("Invalid \\escape", i)),
                        });
                        i += 2;
                        continue;
                    }
                    let Some(mut u) = self.hex4(i + 2) else {
                        return Err(syntax("Invalid \\uXXXX escape", i + 1));
                    };
                    let mut next = i + 6;
                    if (0xd800..=0xdbff).contains(&u)
                        && self.at(next) == Some('\\')
                        && self.at(next + 1) == Some('u')
                        && next + 6 < self.s.len()
                    {
                        let Some(low) = self.hex4(next + 2) else {
                            return Err(syntax("Invalid \\uXXXX escape", next + 1));
                        };
                        if (0xdc00..=0xdfff).contains(&low) {
                            u = 0x10000 + ((u - 0xd800) << 10) + (low - 0xdc00);
                            next += 6;
                        }
                    }
                    let Some(ch) = char::from_u32(u) else {
                        return Err(JsonError::LoneSurrogate { at: i });
                    };
                    out.push(ch);
                    i = next;
                }
                c if u32::from(c) < 0x20 => {
                    return Err(syntax("Invalid control character at", i));
                }
                c => {
                    out.push(c);
                    i += 1;
                }
            }
        }
    }

    fn object(&self, i: usize, depth: usize) -> R<(Json, usize)> {
        if depth > MAX_DEPTH {
            return Err(JsonError::TooDeep { at: i });
        }
        let mut pairs: Vec<(String, Json)> = Vec::new();
        let mut i = self.ws(i);
        if self.at(i) != Some('}') {
            loop {
                if self.at(i) != Some('"') {
                    return Err(syntax(
                        "Expecting property name enclosed in double quotes",
                        i,
                    ));
                }
                let (key, after) = self.string(i + 1)?;
                i = self.ws(after);
                if self.at(i) != Some(':') {
                    return Err(syntax("Expecting ':' delimiter", i));
                }
                i = self.ws(i + 1);
                let Some((value, after)) = self.value(i, depth)? else {
                    return Err(syntax("Expecting value", i));
                };
                pairs.push((key, value));
                i = self.ws(after);
                match self.at(i) {
                    Some('}') => break,
                    Some(',') => {}
                    _ => return Err(syntax("Expecting ',' delimiter", i)),
                }
                let comma = i;
                i = self.ws(i + 1);
                if self.at(i) == Some('}') {
                    return Err(syntax("Illegal trailing comma before end of object", comma));
                }
            }
        }
        // The hook runs once the object is closed.
        for (n, (k, _)) in pairs.iter().enumerate() {
            if pairs[..n].iter().any(|(seen, _)| seen == k) {
                return Err(JsonError::DuplicateKey(k.clone()));
            }
        }
        Ok((Json::Object(pairs), i + 1))
    }

    fn array(&self, i: usize, depth: usize) -> R<(Json, usize)> {
        if depth > MAX_DEPTH {
            return Err(JsonError::TooDeep { at: i });
        }
        let mut items = Vec::new();
        let mut i = self.ws(i);
        if self.at(i) != Some(']') {
            loop {
                let Some((value, after)) = self.value(i, depth)? else {
                    return Err(syntax("Expecting value", i));
                };
                items.push(value);
                i = self.ws(after);
                match self.at(i) {
                    Some(']') => break,
                    Some(',') => {}
                    _ => return Err(syntax("Expecting ',' delimiter", i)),
                }
                let comma = i;
                i = self.ws(i + 1);
                if self.at(i) == Some(']') {
                    return Err(syntax("Illegal trailing comma before end of array", comma));
                }
            }
        }
        Ok((Json::Array(items), i + 1))
    }
}

/// `json.loads(text, object_pairs_hook=<refuse repeats>, parse_constant=<refuse>)`.
///
/// # Errors
///
/// [`JsonError`] for everything the reference refuses, plus the two differences in the
/// module documentation.
pub(crate) fn loads(text: &str) -> Result<Json, JsonError> {
    let sc = Scanner {
        s: text.chars().collect(),
    };
    if sc.at(0) == Some('\u{feff}') {
        return Err(syntax("Unexpected UTF-8 BOM (decode using utf-8-sig)", 0));
    }
    let start = sc.ws(0);
    let Some((value, end)) = sc.value(start, 0)? else {
        return Err(syntax("Expecting value", start));
    };
    let end = sc.ws(end);
    if end != sc.s.len() {
        return Err(syntax("Extra data", end));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(v: &Json) -> &PyInt {
        match v {
            Json::Int(i) => i,
            other => panic!("not an int: {other:?}"),
        }
    }

    #[test]
    fn reads_like_python() {
        let v = loads(" {\"a\": [1, -0, 2.5e1, true, null, \"\\u00e9\\ud83d\\ude00\"]} ").unwrap();
        let Json::Array(items) = v.get("a").unwrap() else {
            panic!("array")
        };
        assert!(int(&items[1]).is_zero());
        assert_eq!(items[2], Json::Float(25.0));
        assert_eq!(items[5], Json::Str("\u{e9}\u{1f600}".into()));
        assert_eq!(loads("1e400").unwrap(), Json::Float(f64::INFINITY));
        let big = loads(&"9".repeat(30)).unwrap();
        assert_eq!(int(&big).saturating_i64(), i64::MAX);
        assert!(loads(&"1".repeat(4300)).is_ok());
        assert_eq!(loads(&"1".repeat(4301)), Err(JsonError::IntTooLong));
    }

    #[test]
    fn refuses_like_python() {
        for bad in [
            "",
            "[1,]",
            "{\"a\":1,}",
            "01",
            "[NaN]",
            "-Infinity",
            "\"\t\"",
            "\u{feff}1",
        ] {
            assert!(loads(bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            loads("{\"a\":1,\"a\":2}"),
            Err(JsonError::DuplicateKey("a".into()))
        );
        // The syntax error comes before the object closes, so the repeat is never seen.
        assert!(matches!(
            loads("{\"a\":1,\"a\":2,"),
            Err(JsonError::Syntax { .. })
        ));
        assert!(matches!(
            loads("\"\\ud800\""),
            Err(JsonError::LoneSurrogate { .. })
        ));
        assert!(matches!(
            loads(&"[".repeat(MAX_DEPTH + 1)),
            Err(JsonError::TooDeep { .. })
        ));
    }
}
