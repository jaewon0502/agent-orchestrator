//! Canonical JSON, as the reference's `store.repo.dumps` writes it: keys sorted, no white
//! space, non-ASCII kept, floats as Python's `repr`.
//!
//! The text matters beyond its value: the reference compares stored JSON as text in places
//! (hold fingerprints, `kv` values), so a database either program wrote must read the same.

use std::io;

use serde::Serialize;
use serde_json::Value;
use serde_json::ser::{Formatter, Serializer};

/// `json.dumps(obj, sort_keys=True, separators=(",", ":"), ensure_ascii=False)`.
///
/// Keys come out sorted because `serde_json::Map` is ordered by key, and UTF-8 byte order
/// is code point order, which is how Python sorts `str`.
#[must_use]
pub fn dumps(value: &Value) -> String {
    let mut out = Vec::new();
    let mut ser = Serializer::with_formatter(&mut out, PythonFormatter);
    value
        .serialize(&mut ser)
        .expect("a JSON value always serializes into memory");
    String::from_utf8(out).expect("serde_json writes UTF-8")
}

/// The compact formatter (the trait's defaults) with Python's float text.
struct PythonFormatter;

impl Formatter for PythonFormatter {
    fn write_f64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        writer.write_all(float_repr(value).as_bytes())
    }

    fn write_f32<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f32) -> io::Result<()> {
        writer.write_all(float_repr(f64::from(value)).as_bytes())
    }
}

/// Python's `repr(float)` for a finite value: the shortest digits that read back the same,
/// in positional form when the decimal exponent is in `-4..16` and in `1e+16` form
/// otherwise. Positional integers keep a `.0`.
#[must_use]
pub fn float_repr(value: f64) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    // `{:e}` gives the shortest round-trip digits: "-1.2345e-5", "1e16", "0e0". When the value
    // lies exactly halfway between two candidates of that length, it does not pick the even
    // last digit as Python does (1 + 2**-17: "...313" where Python writes "...312"). Formatting
    // the same number of digits with a precision rounds the exact value half to even, so that
    // text is kept whenever it reads back as the same value.
    let shortest = format!("{value:e}");
    let len = shortest
        .split('e')
        .next()
        .map_or(1, |m| m.chars().filter(char::is_ascii_digit).count());
    let exact = format!("{value:.prec$e}", prec = len.saturating_sub(1));
    let sci = if exact.parse::<f64>().ok() == Some(value) {
        exact
    } else {
        shortest
    };
    let (mantissa, exp) = sci.split_once('e').expect("LowerExp writes an exponent");
    let exp: i32 = exp.parse().expect("LowerExp writes an integer exponent");
    let (sign, mantissa) = match mantissa.strip_prefix('-') {
        Some(m) => ("-", m),
        None => ("", mantissa),
    };
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    if !(-4..16).contains(&exp) {
        let (first, rest) = digits.split_at(1);
        let frac = if rest.is_empty() {
            String::new()
        } else {
            format!(".{rest}")
        };
        let esign = if exp < 0 { '-' } else { '+' };
        return format!("{sign}{first}{frac}e{esign}{:02}", exp.unsigned_abs());
    }
    let point = exp + 1; // digits before the decimal point
    let body = if point <= 0 {
        let zeros = "0".repeat(point.unsigned_abs() as usize);
        format!("0.{zeros}{digits}")
    } else {
        let point = point as usize;
        if digits.len() <= point {
            format!("{digits}{}.0", "0".repeat(point - digits.len()))
        } else {
            format!("{}.{}", &digits[..point], &digits[point..])
        }
    };
    format!("{sign}{body}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn floats_read_as_python_writes_them() {
        for (v, want) in [
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1.0, "1.0"),
            (123.456, "123.456"),
            (1e15, "1000000000000000.0"),
            (1e16, "1e+16"),
            (1.5e16, "1.5e+16"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (1.25e-7, "1.25e-07"),
            (1e300, "1e+300"),
            (5e-324, "5e-324"),
            (1_765_459_200.125, "1765459200.125"),
            (-2.5, "-2.5"),
            (0.1, "0.1"),
        ] {
            assert_eq!(float_repr(v), want, "{v:e}");
        }
    }

    /// Values exactly halfway between two shortest candidates: Python keeps the even digit.
    #[test]
    fn halfway_floats_round_to_the_even_digit_as_python_does() {
        for (bits, want) in [
            (0x3ff8_0000_0000_0000, "1.5"),
            (0x3ff0_0008_0000_0000, "1.0000076293945312"),
            (0xbff0_0008_0000_0000, "-1.0000076293945312"),
            (0x41da_3a56_9000_4000, "1760123456.0039062"),
            (0xc1da_3a56_9000_4000, "-1760123456.0039062"),
            (0x430c_6bf5_2634_0002, "1000000000000000.2"),
            (0xc30c_6bf5_2634_0002, "-1000000000000000.2"),
        ] {
            assert_eq!(float_repr(f64::from_bits(bits)), want, "{bits:#x}");
        }
    }

    #[test]
    fn dumps_sorts_keys_and_keeps_non_ascii() {
        let v = json!({"b": [1, 2.0, "\u{e9}\n\u{1}"], "a": {"z": null, "\u{d55c}": true}});
        assert_eq!(
            dumps(&v),
            "{\"a\":{\"z\":null,\"\u{d55c}\":true},\"b\":[1,2.0,\"\u{e9}\\n\\u0001\"]}"
        );
    }
}
