//! How Python decides a source file's encoding (PEP 263), in the two places the reference
//! uses: `tokenize.detect_encoding` decides how the line rules read the file, and the C
//! tokenizer behind `ast.parse(bytes)` decides how the file parses. They agree except for
//! a lone CR in the first lines, which only the C tokenizer reads as a line end.

use std::sync::LazyLock;

use regex::bytes::Regex;

use super::tables::{CODEC_ALIASES, CODEC_MODULES};

const BOM: &[u8] = b"\xef\xbb\xbf";

/// A codec, as far as these checks tell codecs apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Codec {
    Utf8,
    /// UTF-8 after a byte order mark.
    Utf8Sig,
    Latin1,
    Ascii,
    /// Any other codec Python knows (cp1252, utf-16, ...). These checks do not decode it.
    Other,
}

/// What Python makes of a file's encoding: a codec, or None when it refuses the file
/// (an unknown codec, a cookie that conflicts with a BOM, a first line that is not UTF-8).
pub(super) type Encoding = Option<Codec>;

/// `tokenize.detect_encoding(io.BytesIO(data).readline)`, as the codec it names.
pub(super) fn detect(data: &[u8]) -> Encoding {
    let mut lines = data.split_inclusive(|&b| b == b'\n');
    from_lines(lines.next().unwrap_or_default(), lines.next(), true)
}

/// The encoding the C tokenizer reads `data` in for `ast.parse`: lines end at "\r\n",
/// "\r" or "\n" there.
pub(super) fn for_parse(data: &[u8]) -> Encoding {
    let ends = |b: &[u8]| {
        let mut at = 0;
        while at < b.len() {
            match b[at] {
                b'\n' => return at + 1,
                b'\r' if b.get(at + 1) == Some(&b'\n') => return at + 2,
                b'\r' => return at + 1,
                _ => at += 1,
            }
        }
        b.len()
    };
    let body = data.strip_prefix(BOM).unwrap_or(data);
    let first_end = ends(body);
    let first = &data[..first_end + (data.len() - body.len())];
    let second = &body[first_end..];
    let second = &second[..ends(second)];
    // The C tokenizer reads a line it has translated to "\n"; the cookie rules below only
    // look at "\r" and "\n" as the end of the line, so the raw ends do not change them.
    // The C tokenizer finds the cookie in the raw bytes, without decoding the line first.
    from_lines(first, (!second.is_empty()).then_some(second), false)
}

fn from_lines(first: &[u8], second: Option<&[u8]>, utf8: bool) -> Encoding {
    static BLANK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\A[ \t\x0c]*(?:[#\r\n]|\z)").expect("static pattern"));
    let (first, bom) = match first.strip_prefix(BOM) {
        Some(rest) => (rest, true),
        None => (first, false),
    };
    let default = Some(if bom { Codec::Utf8Sig } else { Codec::Utf8 });
    if first.is_empty() {
        return default;
    }
    if let Some(found) = cookie(first, bom, utf8)? {
        return Some(found);
    }
    if !BLANK.is_match(first) {
        return default;
    }
    match second {
        None | Some([]) => default,
        Some(second) => cookie(second, bom, utf8)?.or(default),
    }
}

/// `find_cookie`: Some(None) for a line with no declaration, None when Python refuses it.
/// `utf8`: the line must decode as UTF-8 first, as `tokenize` requires.
fn cookie(line: &[u8], bom: bool, utf8: bool) -> Option<Option<Codec>> {
    static COOKIE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?-u)\A[ \t\x0c]*#[^\n]*?coding[:=][ \t]*([-A-Za-z0-9_.]+)")
            .expect("static pattern")
    });
    if utf8 {
        std::str::from_utf8(line).ok()?;
    }
    let Some(found) = COOKIE.captures(line) else {
        return Some(None);
    };
    // The capture is ASCII by the pattern.
    let name = normal_name(std::str::from_utf8(&found[1]).ok()?);
    let codec = lookup(&name)?;
    if bom {
        return (name == "utf-8").then_some(Some(Codec::Utf8Sig));
    }
    Some(Some(codec))
}

/// `tokenize._get_normal_name`.
fn normal_name(orig: &str) -> String {
    let enc: String = orig
        .chars()
        .take(12)
        .map(|c| {
            if c == '_' {
                '-'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    if enc == "utf-8" || enc.starts_with("utf-8-") {
        return "utf-8".into();
    }
    let latin = ["latin-1", "iso-8859-1", "iso-latin-1"];
    if latin
        .iter()
        .any(|l| enc == *l || enc.strip_prefix(l).is_some_and(|r| r.starts_with('-')))
    {
        return "iso-8859-1".into();
    }
    orig.into()
}

/// `codecs.lookup(name)` with only the `encodings` search function (`-I -S`), as the
/// codec module it finds; None for LookupError.
fn lookup(name: &str) -> Option<Codec> {
    let norm = normalize(&name.to_ascii_lowercase());
    let alias = |key: &str| {
        CODEC_ALIASES
            .binary_search_by(|(k, _)| (*k).cmp(key))
            .ok()
            .map(|i| CODEC_ALIASES[i].1)
    };
    let aliased = alias(&norm).or_else(|| alias(&norm.replace('.', "_")));
    let module = aliased
        .into_iter()
        .chain([norm.as_str()])
        .find(|m| !m.is_empty() && !m.contains('.') && CODEC_MODULES.contains(m))?;
    Some(match module {
        "utf_8" => Codec::Utf8,
        "utf_8_sig" => Codec::Utf8Sig,
        "latin_1" => Codec::Latin1,
        "ascii" => Codec::Ascii,
        _ => Codec::Other,
    })
}

/// `encodings.normalize_encoding` for an ASCII name.
fn normalize(name: &str) -> String {
    let mut out = String::new();
    let mut punct = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '.' {
            if punct && !out.is_empty() {
                out.push('_');
            }
            out.push(c);
            punct = false;
        } else {
            punct = true;
        }
    }
    out
}

/// The text Python reads for line rules: `data.decode(codec, errors="replace")`, for the
/// codecs these checks decode themselves.
pub(super) fn decode_lossy(data: &[u8], codec: Codec) -> Option<String> {
    match codec {
        Codec::Utf8 | Codec::Utf8Sig => Some(String::from_utf8_lossy(data).into_owned()),
        Codec::Latin1 => Some(data.iter().map(|&b| char::from(b)).collect()),
        Codec::Ascii => Some(
            data.iter()
                .map(|&b| {
                    if b.is_ascii() {
                        char::from(b)
                    } else {
                        '\u{fffd}'
                    }
                })
                .collect(),
        ),
        Codec::Other => None,
    }
}

/// The source text `ast.parse` reads, strictly decoded; None where Python raises.
pub(super) fn decode_strict(data: &[u8], codec: Codec) -> Option<String> {
    match codec {
        Codec::Utf8 | Codec::Utf8Sig => {
            let body = data.strip_prefix(BOM).unwrap_or(data);
            // Ruff's lexer consumes one leading BOM on its own, so a second BOM after
            // the file's leading BOM would slip through even though Python rejects U+FEFF.
            if body.starts_with(BOM) {
                return None;
            }
            std::str::from_utf8(body).ok().map(str::to_owned)
        }
        Codec::Latin1 => Some(data.iter().map(|&b| char::from(b)).collect()),
        Codec::Ascii => data
            .is_ascii()
            .then(|| String::from_utf8_lossy(data).into_owned()),
        Codec::Other => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_coding_declarations_as_python_does() {
        for (text, want) in [
            (
                &b"\"\"\"Decoding helpers.\"\"\"\nx = 1\n"[..],
                Some(Codec::Utf8),
            ),
            (b"import encodings\n# coding: latin-1\n", Some(Codec::Utf8)),
            (b"x = 1  # transcoding: done\n", Some(Codec::Utf8)),
            (b"# -*- coding: utf-8 -*-\nx = 1\n", Some(Codec::Utf8)),
            (
                b"#!/usr/bin/env python\n# vim: set fileencoding=UTF_8 :\n",
                Some(Codec::Utf8),
            ),
            (b"# coding=utf-8-sig\n", Some(Codec::Utf8)),
            (b"# coding=utf_8_sig\n", Some(Codec::Utf8)),
            (b"\n# -*- coding: latin-1 -*-\n", Some(Codec::Latin1)),
            (b"# coding: cp819\n", Some(Codec::Latin1)),
            (b"# coding: US-ASCII\n", Some(Codec::Ascii)),
            (b"# coding: cp1252\n", Some(Codec::Other)),
            (b"# coding: no-such-codec\n", None),
            (b"# coding: utf8-sig\n", None),
            (b"# a\n# b\n# coding: latin-1\n", Some(Codec::Utf8)),
            (b"\xef\xbb\xbfx = 1\n", Some(Codec::Utf8Sig)),
            (b"\xef\xbb\xbf# coding: latin-1\n", None),
            (b"\xef\xbb\xbf# coding: utf-8\n", Some(Codec::Utf8Sig)),
            (b"# \xff\n", None),
            (b"x = '\xff'\n", None),
            (b"x = 1\n# \xff\n", Some(Codec::Utf8)),
        ] {
            assert_eq!(detect(text), want, "{text:?}");
        }
    }

    #[test]
    fn the_parser_ends_a_line_at_a_lone_cr() {
        let text = b"#a\r#b\r# coding: latin-1\n";
        assert_eq!(detect(text), Some(Codec::Latin1));
        assert_eq!(for_parse(text), Some(Codec::Utf8));
        assert_eq!(for_parse(b"#a\r# coding: latin-1\n"), Some(Codec::Latin1));
        let text = b"# coding: latin-1 \xff\n";
        assert_eq!(detect(text), None);
        assert_eq!(for_parse(text), Some(Codec::Latin1));
    }

    #[test]
    fn decode_strict_rejects_second_leading_bom() {
        assert_eq!(
            decode_strict(b"\xef\xbb\xbfx = 1\n", Codec::Utf8Sig).as_deref(),
            Some("x = 1\n")
        );
        assert_eq!(
            decode_strict(b"\xef\xbb\xbfx = \"\xef\xbb\xbf\"\n", Codec::Utf8Sig).as_deref(),
            Some("x = \"\u{feff}\"\n")
        );
        assert_eq!(
            decode_strict(b"\xef\xbb\xbf\xef\xbb\xbfx = 1\n", Codec::Utf8Sig),
            None
        );
    }
}
