//! Python `str` behaviour the ported modules depend on: whitespace, line breaks, word
//! characters and digits as Python's own methods and `re` see them.
//!
//! Character classes come from the Unicode tables of the `regex` crate, so a character that
//! is new in a later Unicode version than the Python's can be classed differently; the parity
//! tests keep to characters both know.

use std::sync::LazyLock;

use regex::Regex;

/// Python's `str.isspace`.
pub(crate) fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// `text[:chars]`: the first `chars` characters, never cutting one.
pub(crate) fn py_prefix(text: &str, chars: usize) -> &str {
    match text.char_indices().nth(chars) {
        Some((at, _)) => &text[..at],
        None => text,
    }
}

/// Python's `str.strip()`.
pub(crate) fn py_strip(text: &str) -> &str {
    text.trim_matches(py_space)
}

/// Python's `str.rstrip()`.
pub(crate) fn py_rstrip(text: &str) -> &str {
    text.trim_end_matches(py_space)
}

/// Python's `str.split()` with no separator: runs of whitespace split, no empty parts.
pub(crate) fn py_split(text: &str) -> impl Iterator<Item = &str> {
    text.split(py_space).filter(|p| !p.is_empty())
}

/// Python's `str.splitlines()`.
pub(crate) fn py_lines(text: &str) -> Vec<&str> {
    line_spans(text)
        .into_iter()
        .map(|(start, end, _)| &text[start..end])
        .collect()
}

/// Python's `str.splitlines(keepends=True)`.
pub(crate) fn py_lines_keepends(text: &str) -> Vec<&str> {
    line_spans(text)
        .into_iter()
        .map(|(start, _, next)| &text[start..next])
        .collect()
}

/// Each line's start, the end of its text and the end of its line break, as Python's
/// `str.splitlines()` breaks lines.
fn line_spans(text: &str) -> Vec<(usize, usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let brk = matches!(
            c,
            '\n' | '\r'
                | '\x0b'
                | '\x0c'
                | '\x1c'
                | '\x1d'
                | '\x1e'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if brk {
            let mut end = i + c.len_utf8();
            if c == '\r'
                && let Some(&(j, '\n')) = chars.peek()
            {
                chars.next();
                end = j + 1;
            }
            out.push((start, i, end));
            start = end;
        }
    }
    if start < text.len() {
        out.push((start, text.len(), text.len()));
    }
    out
}

fn class_match(re: &Regex, c: char) -> bool {
    let mut buf = [0u8; 4];
    re.is_match(c.encode_utf8(&mut buf))
}

static WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[\p{L}\p{N}_]\z").expect("word class"));
static DECIMAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A\p{Nd}\z").expect("decimal class"));

/// A character Python's `re` counts as `\w` (`str.isalnum()` or `_`).
pub(crate) fn py_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || (!c.is_ascii() && class_match(&WORD, c))
}

/// Python's `str.isdecimal` for one character (general category Nd).
pub(crate) fn py_decimal(c: char) -> bool {
    c.is_ascii_digit() || (!c.is_ascii() && class_match(&DECIMAL, c))
}

/// The value of a decimal digit (`unicodedata.decimal`). Unicode encodes each set of decimal
/// digits as ten consecutive code points from zero, sets back to back, so the value is the
/// distance from the start of the run of digits, modulo ten.
pub(crate) fn decimal_value(c: char) -> Option<u32> {
    if c.is_ascii_digit() {
        return c.to_digit(10);
    }
    if !py_decimal(c) {
        return None;
    }
    let mut below = 0u32;
    let mut cp = c as u32;
    while let Some(prev) = cp.checked_sub(1).and_then(char::from_u32) {
        if !py_decimal(prev) {
            break;
        }
        below += 1;
        cp -= 1;
    }
    Some(below % 10)
}

/// Characters for which Python's `str.isdigit` holds but `str.isdecimal` does not
/// (superscripts, circled digits and the like): `int()` refuses them. Generated from
/// Python 3.13 (Unicode 15.1); the parity test checks it.
pub const DIGIT_NOT_DECIMAL: &[(u32, u32)] = &[
    (0xb2, 0xb3),
    (0xb9, 0xb9),
    (0x1369, 0x1371),
    (0x19da, 0x19da),
    (0x2070, 0x2070),
    (0x2074, 0x2079),
    (0x2080, 0x2089),
    (0x2460, 0x2468),
    (0x2474, 0x247c),
    (0x2488, 0x2490),
    (0x24ea, 0x24ea),
    (0x24f5, 0x24fd),
    (0x24ff, 0x24ff),
    (0x2776, 0x277e),
    (0x2780, 0x2788),
    (0x278a, 0x2792),
    (0x10a40, 0x10a43),
    (0x10e60, 0x10e68),
    (0x11052, 0x1105a),
    (0x1f100, 0x1f10a),
];

/// Python's `str.isdigit` for one character.
pub(crate) fn py_digit(c: char) -> bool {
    let cp = c as u32;
    py_decimal(c)
        || DIGIT_NOT_DECIMAL
            .iter()
            .any(|&(a, b)| (a..=b).contains(&cp))
}

/// Python's `int()` of a string of decimal digits, saturating at `u64::MAX`; `None` when a
/// character is not a decimal digit.
pub(crate) fn decimal_number(digits: &str) -> Option<u64> {
    let mut n: u64 = 0;
    for c in digits.chars() {
        let d = decimal_value(c)?;
        n = n.saturating_mul(10).saturating_add(u64::from(d));
    }
    Some(n)
}

/// Python's `sum()` of floats (3.12 and later): Neumaier's compensated summation, the
/// compensation added at the end when it is non-zero and finite.
pub(crate) fn py_fsum(values: impl IntoIterator<Item = f64>) -> f64 {
    let mut total = 0.0_f64;
    let mut c = 0.0_f64;
    for x in values {
        let t = total + x;
        if total.abs() >= x.abs() {
            c += (total - t) + x;
        } else {
            c += (x - t) + total;
        }
        total = t;
    }
    if c != 0.0 && c.is_finite() {
        total += c;
    }
    total
}

/// Python's `repr()` of a `str`, for messages that quote a value the way the reference
/// does. Escapes follow Python for ASCII and Latin-1 (control characters, the no-break and
/// soft hyphen); other characters are written as they are, where Python would escape the
/// ones it does not count as printable.
pub(crate) fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c < ' ' || ('\x7f'..='\u{a0}').contains(&c) || c == '\u{ad}' => {
                out.push_str(&format!("\\x{:02x}", u32::from(c)));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digits_and_words() {
        assert_eq!(decimal_number("0123"), Some(123));
        assert_eq!(decimal_number("\u{663}\u{660}"), Some(30));
        assert_eq!(decimal_number("\u{1d7d8}\u{1d7e3}"), Some(1));
        assert_eq!(decimal_number("\u{b2}"), None);
        assert!(py_digit('\u{b2}') && !py_decimal('\u{b2}'));
        assert_eq!(decimal_number("99999999999999999999999"), Some(u64::MAX));
        assert!(py_word('\u{e9}') && py_word('\u{b2}') && !py_word('\u{301}') && !py_word('-'));
        assert_eq!(
            py_split(" a\x1cb  c\n").collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        assert_eq!(py_lines("a\r\nb\x1dc"), ["a", "b", "c"]);
        assert_eq!(
            py_lines_keepends("a\r\nb\x1dc\r\r\n\u{2028}"),
            ["a\r\n", "b\x1d", "c\r", "\r\n", "\u{2028}"]
        );
        assert_eq!(py_lines_keepends("x"), ["x"]);
        assert_eq!(py_lines_keepends(""), Vec::<&str>::new());
    }
}
