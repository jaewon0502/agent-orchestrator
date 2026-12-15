//! Display-only text and references (DESIGN.md §27.2).
//!
//! `DisplayText` is text the screens only draw (§31 I4): never a target, never a command,
//! never a URL to open. Targets are [`TargetRef`]s, whose id must be a whole manager id.
//! `MessageRef` and `PlainMessageRef` are in [`crate::message`].
//!
//! [`strip_terminal_controls`] and [`is_terminal_safe`] are the terminal-safety part of the
//! engine's cleaning (§27.2 rule (1)), and `DisplayText` applies them on every path. They are not
//! the whole cleaning: secret masking, NFKC and the `‹›` swap stay in the engine's `clean_text`
//! (reference `session.clean_text`), which must still run before text becomes a `DisplayText`.

use crate::ids::{self, Kind};
use serde::de::{self, Deserializer, Visitor};
use serde::ser::{Error as _, Serializer};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fmt;

/// Whether a terminal may draw `s` as it is: no control character but `\n` (C0, DEL, C1, so no
/// ESC or 8-bit CSI, OSC, DCS, SOS, PM or APC introducer either), no format character (bidi
/// controls, zero-width characters, tag characters, the soft hyphen, ...) and no line or
/// paragraph separator. Exactly the texts [`strip_terminal_controls`] leaves as they are.
#[must_use]
pub fn is_terminal_safe(s: &str) -> bool {
    !s.chars().any(blocked)
}

/// `s` without what a terminal would act on or what hides or reorders text, for drawing as plain
/// text (§27.2 rule (1), §31 I4). Terminal safety only: it masks no secret, so it does not replace
/// the engine's cleaning. It never fails, and the result passes [`is_terminal_safe`].
///
/// - A complete escape sequence goes whole: CSI (`ESC [` or 8-bit U+009B, parameters,
///   intermediates, final byte), OSC, DCS, SOS, PM and APC (`ESC ]`, `ESC P`, `ESC X`, `ESC ^`,
///   `ESC _` or their 8-bit forms, printable text, then BEL or ST), and the other `ESC`
///   sequences (`ESC ( B`, `ESC c`, ...). Of an unfinished one only the introducer goes, so a
///   stray ESC hides nothing after it: `ESC ]0;title` without its end leaves `]0;title`.
/// - `\r\n`, a lone `\r`, U+2028 and U+2029 become `\n`, and a tab becomes a space, as the
///   reference does (`session.clean_text` turns `\r` into `\n`, then `_strip_controls` maps the
///   rest). `\n` stays.
/// - Every other control character (C0, DEL, C1) and every format character (Unicode 16
///   `General_Category=Cf`, with the unassigned rest of U+2060..U+206F and U+E0000..U+E007F)
///   goes. Unlike the reference `_strip_controls`, private-use (`Co`) and other unassigned
///   (`Cn`) characters stay: they cannot drive a terminal. (`Cs` cannot occur in a `str`.)
///
/// Character by character on `char`s, so never inside a UTF-8 sequence. Borrows `s` when it is
/// already safe.
#[must_use]
pub fn strip_terminal_controls(s: &str) -> Cow<'_, str> {
    if is_terminal_safe(s) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        if let Some(n) = escape_sequence_len(rest) {
            rest = &rest[n..];
            continue;
        }
        rest = &rest[c.len_utf8()..];
        match c {
            '\r' => {
                out.push('\n');
                rest = rest.strip_prefix('\n').unwrap_or(rest);
            }
            '\u{2028}' | '\u{2029}' => out.push('\n'),
            '\t' => out.push(' '),
            c if blocked(c) => {}
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// A character [`is_terminal_safe`] refuses.
fn blocked(c: char) -> bool {
    (c.is_control() && c != '\n') || format_char(c) || matches!(c, '\u{2028}' | '\u{2029}')
}

/// Unicode 16 `General_Category=Cf`, plus the unassigned code points left in the blocks of the
/// invisible operators (U+2065) and the tag characters (U+E0000, U+E0002..U+E001F), so that a
/// later Unicode version cannot add one there unseen.
const fn format_char(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{600}'..='\u{605}'
            | '\u{61c}'
            | '\u{6dd}'
            | '\u{70f}'
            | '\u{890}'..='\u{891}'
            | '\u{8e2}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

/// The length in bytes of the complete escape sequence `s` starts with, if it starts with one
/// (ECMA-48 §5.3, §5.4, §5.6, §8.3.89 ST; the xterm BEL end of OSC).
fn escape_sequence_len(s: &str) -> Option<usize> {
    enum Body {
        Csi,
        Text,
        Nf,
    }
    let mut it = s.char_indices().peekable();
    let (_, intro) = it.next()?;
    let body = match intro {
        '\u{1b}' => match it.next()?.1 {
            '[' => Body::Csi,
            ']' | 'P' | 'X' | '^' | '_' => Body::Text,
            ' '..='/' => Body::Nf,
            '0'..='~' => return Some(2),
            _ => return None,
        },
        '\u{9b}' => Body::Csi,
        '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => Body::Text,
        _ => return None,
    };
    match body {
        Body::Csi => {
            while it.next_if(|&(_, c)| matches!(c, '0'..='?')).is_some() {}
            while it.next_if(|&(_, c)| matches!(c, ' '..='/')).is_some() {}
            it.next()
                .filter(|&(_, c)| matches!(c, '@'..='~'))
                .map(|(i, _)| i + 1)
        }
        Body::Nf => {
            while it.next_if(|&(_, c)| matches!(c, ' '..='/')).is_some() {}
            it.next()
                .filter(|&(_, c)| matches!(c, '0'..='~'))
                .map(|(i, _)| i + 1)
        }
        Body::Text => loop {
            match it.next()? {
                (i, '\u{7}') => return Some(i + 1),
                (i, '\u{9c}') => return Some(i + 2),
                (i, '\u{1b}') => {
                    return it.next().filter(|&(_, c)| c == '\\').map(|_| i + 2);
                }
                (_, c) if c.is_control() => return None,
                _ => {}
            }
        },
    }
}

/// Who wrote a piece of text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TextOrigin {
    /// The manager made it (paths, number phrases).
    Engine,
    /// A person wrote it: a sentence, an attached file, an editor result.
    Human,
    /// A planning, counter-question, blueprint or judging model wrote it.
    Model,
    /// Worker output, tool input (paths, commands), diffs, logs.
    Worker,
    /// Outside data: the web, datasets, issue bodies.
    External,
}

impl TextOrigin {
    /// Model, worker and outside text is always tainted.
    pub const fn always_tainted(self) -> bool {
        matches!(
            self,
            TextOrigin::Model | TextOrigin::Worker | TextOrigin::External
        )
    }
}

/// Text the engine has already cleaned (`session.clean_text`: control, ESC, OSC, direction,
/// zero-width and tag characters removed, secrets masked) and the screens draw as plain text.
///
/// Its text is always terminal-safe ([`is_terminal_safe`]): [`DisplayText::new`], decoding and
/// encoding all pass it through [`strip_terminal_controls`], and none of them refuses a text, so
/// an unclean log line costs its control characters and never the snapshot holding it. Encoding
/// also writes `tainted` as true for model, worker and external text, as the decoder demands;
/// both cover a value whose public fields were written after it was built.
///
/// No `JsonSchema` impl, unlike every type that `ActionSpec`, `CommandSpec`, `TargetRef` and
/// `StatusJson` reach: those derive it under the `schema` feature, so a `DisplayText` anywhere
/// inside them, in any variant of any enum, does not compile with that feature on (xtask turns
/// it on, so every workspace build has it). That is the compile-time half of the §31 I4 check.
/// `tests/contract_types.rs` fails if this type gets an impl, or if a serde `skip` or a
/// schemars attribute could hide a field from the derive.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, try_from = "DisplayTextWire")]
pub struct DisplayText {
    pub text: String,
    pub origin: TextOrigin,
    /// Always true when `origin` is model, worker or external; decoding refuses `false` there.
    pub tainted: bool,
    #[serde(default)]
    pub truncated: bool,
}

impl DisplayText {
    /// Text of `origin`, tainted exactly when the origin always is, with terminal control
    /// characters stripped ([`strip_terminal_controls`]).
    pub fn new(text: impl Into<String>, origin: TextOrigin) -> Self {
        Self {
            text: terminal_safe(text.into()),
            origin,
            tainted: origin.always_tainted(),
            truncated: false,
        }
    }

    /// The text. Terminal-safe unless a write to the public field put something else there;
    /// encoding strips it again.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub fn origin(&self) -> TextOrigin {
        self.origin
    }

    /// Whether the text is tainted: always for model, worker and external text, as encoded.
    #[must_use]
    pub fn tainted(&self) -> bool {
        self.tainted || self.origin.always_tainted()
    }

    #[must_use]
    pub fn truncated(&self) -> bool {
        self.truncated
    }
}

fn terminal_safe(text: String) -> String {
    match strip_terminal_controls(&text) {
        Cow::Borrowed(_) => text,
        Cow::Owned(clean) => clean,
    }
}

impl Serialize for DisplayText {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            text: &'a str,
            origin: TextOrigin,
            tainted: bool,
            truncated: bool,
        }
        let Self {
            text,
            origin,
            tainted: _,
            truncated,
        } = self;
        Wire {
            text: &strip_terminal_controls(text),
            origin: *origin,
            tainted: self.tainted(),
            truncated: *truncated,
        }
        .serialize(s)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DisplayTextWire {
    text: String,
    origin: TextOrigin,
    tainted: bool,
    #[serde(default)]
    truncated: bool,
}

impl TryFrom<DisplayTextWire> for DisplayText {
    type Error = String;

    fn try_from(w: DisplayTextWire) -> Result<Self, String> {
        if w.origin.always_tainted() && !w.tainted {
            return Err(format!("{:?} text must be tainted", w.origin));
        }
        Ok(Self {
            text: terminal_safe(w.text),
            origin: w.origin,
            tainted: w.tainted,
            truncated: w.truncated,
        })
    }
}

/// What an action or a row points at: always a manager id, never text pulled out of a
/// `DisplayText`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields, try_from = "TargetRefWire")]
pub struct TargetRef {
    pub kind: Kind,
    /// Passes `ids::parse_canonical_id` for `kind`: `G1`, never `G01`.
    pub id: String,
}

impl TargetRef {
    pub fn new(kind: Kind, id: impl Into<String>) -> Result<Self, ids::NotAnId> {
        let id = id.into();
        check_target_id(kind, &id)?;
        Ok(Self { kind, id })
    }

    #[must_use]
    pub fn kind(&self) -> Kind {
        self.kind
    }

    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }
}

fn check_target_id(kind: Kind, id: &str) -> Result<(), ids::NotAnId> {
    ids::parse_canonical_id(id, Some(kind)).map(|_| ())
}

/// Refuses an `id` that [`TargetRef::new`] refuses, as decoding does.
impl Serialize for TargetRef {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            kind: Kind,
            id: &'a str,
        }
        let Self { kind, id } = self;
        check_target_id(*kind, id).map_err(S::Error::custom)?;
        Wire { kind: *kind, id }.serialize(s)
    }
}

#[derive(Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
struct TargetRefWire {
    kind: Kind,
    id: String,
}

impl TryFrom<TargetRefWire> for TargetRef {
    type Error = ids::NotAnId;

    fn try_from(w: TargetRefWire) -> Result<Self, ids::NotAnId> {
        TargetRef::new(w.kind, w.id)
    }
}

/// An engine value inside a message: `str | int | float | bool | None`. Strings are only
/// engine values (ids, setting names, number strings), never model or worker text.
#[derive(Clone, Debug, PartialEq)]
pub enum Scalar {
    Str(String),
    Int(i64),
    /// Finite with |v| < 2^63; anything else is refused when encoding and when decoding.
    Float(f64),
    Bool(bool),
    Null,
}

/// 2^63. Every f64 at or past this magnitude is a whole number, and serde_json hands integer
/// literals outside i64/u64 to `visit_f64`, so such a float may be an integer that did not fit.
const I64_LIMIT: f64 = 9_223_372_036_854_775_808.0;

/// Why `v` cannot be a `Scalar::Float`, the same rule both ways: finite, and |v| < 2^63
/// (open: `-9223372036854775809` rounds to exactly -2^63).
fn float_problem(v: f64) -> Option<&'static str> {
    if !v.is_finite() {
        Some("is not a JSON number")
    } else if v.abs() >= I64_LIMIT {
        Some("is a whole number that does not fit in an i64")
    } else {
        None
    }
}

impl Serialize for Scalar {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Scalar::Str(v) => s.serialize_str(v),
            Scalar::Int(v) => s.serialize_i64(*v),
            Scalar::Float(v) => match float_problem(*v) {
                None => s.serialize_f64(*v),
                Some(why) => Err(S::Error::custom(format_args!("{v:?} {why}"))),
            },
            Scalar::Bool(v) => s.serialize_bool(*v),
            Scalar::Null => s.serialize_unit(),
        }
    }
}

impl<'de> Deserialize<'de> for Scalar {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;

        impl Visitor<'_> for V {
            type Value = Scalar;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string, number, boolean or null")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Scalar, E> {
                Ok(Scalar::Str(v.to_owned()))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Scalar, E> {
                Ok(Scalar::Str(v))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Scalar, E> {
                Ok(Scalar::Int(v))
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Scalar, E> {
                i64::try_from(v)
                    .map(Scalar::Int)
                    .map_err(|_| E::custom(format_args!("{v} does not fit in an i64")))
            }

            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Scalar, E> {
                match float_problem(v) {
                    None => Ok(Scalar::Float(v)),
                    Some(why) => Err(E::custom(format_args!("{v:?} {why}"))),
                }
            }

            fn visit_bool<E: de::Error>(self, v: bool) -> Result<Scalar, E> {
                Ok(Scalar::Bool(v))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Scalar, E> {
                Ok(Scalar::Null)
            }

            fn visit_none<E: de::Error>(self) -> Result<Scalar, E> {
                Ok(Scalar::Null)
            }
        }

        d.deserialize_any(V)
    }
}

/// So that the types holding a `Scalar` (`PlainMessageRef`) can derive `JsonSchema` for the
/// compile-time half of the §31 I4 check. `StatusJson` does not reach it; if it ever does,
/// `status_schema` stops on the integer without a range, so that its range is decided then.
#[cfg(feature = "schema")]
impl schemars::JsonSchema for Scalar {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Scalar".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({"type": ["string", "integer", "number", "boolean", "null"]})
    }
}

/// `BriefItem.kind` (§27.10): a to-do kind, or another engine word for briefing-only items.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BriefItemKind {
    Todo(crate::TodoKind),
    Other(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip(s: &str) -> String {
        strip_terminal_controls(s).into_owned()
    }

    #[test]
    fn every_char_is_kept_mapped_or_dropped_and_the_result_is_safe() {
        for c in (0..=0x10_FFFF).filter_map(char::from_u32) {
            let s = c.to_string();
            let out = strip(&s);
            let expected = match c {
                '\r' | '\u{2028}' | '\u{2029}' => "\n",
                '\t' => " ",
                c if blocked(c) => "",
                _ => s.as_str(),
            };
            assert_eq!(out, expected, "U+{:04X}", c as u32);
            assert!(is_terminal_safe(&out), "U+{:04X}", c as u32);
            assert_eq!(is_terminal_safe(&s), out == s, "U+{:04X}", c as u32);
        }
        for c in [
            '\n', ' ', 'a', '>', '<', '[', '‹', '한', '\u{301}', '\u{fe0f}', '👍',
        ] {
            assert!(is_terminal_safe(&c.to_string()), "{c:?}");
        }
        for c in [
            '\u{0}', '\u{1b}', '\u{7f}', '\u{85}', '\u{9b}', '\u{9c}', '\u{ad}', '\u{61c}',
        ] {
            assert!(!is_terminal_safe(&c.to_string()), "{c:?}");
        }
        for c in [
            '\u{200b}', '\u{200d}', '\u{200e}', '\u{202e}', '\u{2066}', '\u{feff}',
        ] {
            assert!(!is_terminal_safe(&c.to_string()), "{c:?}");
        }
        for c in [
            '\u{e0001}',
            '\u{e0041}',
            '\u{e007f}',
            '\u{2065}',
            '\u{e0000}',
        ] {
            assert!(!is_terminal_safe(&c.to_string()), "{c:?}");
        }
    }

    #[test]
    fn whole_sequences_go_and_unfinished_ones_lose_only_their_introducer() {
        for (input, out) in [
            ("a\u{1b}[31mb\u{1b}[0m", "ab"),
            ("\u{1b}[?25l\u{1b}[2J\u{1b}[1;1H", ""),
            ("\u{1b}[38;5;196mred", "red"),
            ("\u{9b}31mred", "red"),
            ("\u{1b}]8;;http://x\u{1b}\\link\u{1b}]8;;\u{1b}\\", "link"),
            ("\u{1b}]0;제목\u{7}x", "x"),
            ("\u{1b}]52;c;Y2xpcA==\u{7}x", "x"),
            ("\u{9d}0;t\u{9c}x", "x"),
            ("\u{1b}Pq#0;2;0;0;0\u{1b}\\x", "x"),
            ("\u{90}dcs\u{9c}x", "x"),
            (
                "\u{1b}_apc\u{1b}\\x\u{1b}Xsos\u{1b}\\y\u{1b}^pm\u{1b}\\z",
                "xyz",
            ),
            ("\u{98}sos\u{9c}x\u{9e}pm\u{9c}y\u{9f}apc\u{9c}z", "xyz"),
            ("\u{1b}(Bx\u{1b}#8y\u{1b}cz\u{1b}7w\u{1b}8", "xyzw"),
            ("\u{1b}]0;title", "]0;title"),
            ("\u{1b}]0;t\nx\u{7}", "]0;t\nx"),
            ("\u{1b}]0;t\u{1b}[1mx", "]0;tx"),
            ("\u{1b}[31", "[31"),
            ("\u{1b}[", "["),
            ("\u{1b}[3\u{1b}[4mx", "[3x"),
            ("\u{1b}", ""),
            ("a\u{1b}", "a"),
            ("\u{1b}\u{1b}[31mx", "x"),
            ("\u{1b}한", "한"),
            ("한\u{1b}[1m글", "한글"),
            ("\u{9b}", ""),
            ("\u{9d}open", "open"),
        ] {
            assert_eq!(strip(input), out, "{input:?}");
        }
    }

    #[test]
    fn line_ends_become_newlines_and_tabs_spaces() {
        for (input, out) in [
            ("a\r\nb", "a\nb"),
            ("a\rb", "a\nb"),
            ("a\r\r\nb", "a\n\nb"),
            ("a\u{2028}b\u{2029}c", "a\nb\nc"),
            ("a\tb", "a b"),
            ("a\u{b}\u{c}\u{85}b", "ab"),
            ("a\nb\n", "a\nb\n"),
        ] {
            assert_eq!(strip(input), out, "{input:?}");
        }
    }

    #[test]
    fn stripping_borrows_safe_text_and_is_idempotent() {
        assert!(matches!(
            strip_terminal_controls("방금 > 끝\n"),
            Cow::Borrowed(_)
        ));
        let introducers = [
            "\u{1b}", "\u{1b}[", "\u{1b}]", "\u{1b}P", "\u{1b}(", "\u{9b}", "\u{9d}",
        ];
        for intro in introducers {
            for c in (0..0x300).filter_map(char::from_u32) {
                for s in [
                    format!("{intro}{c}"),
                    format!("{intro}{c}\u{7}"),
                    format!("{intro}1{c}x"),
                ] {
                    let once = strip(&s);
                    assert!(is_terminal_safe(&once), "{s:?} -> {once:?}");
                    assert!(
                        matches!(strip_terminal_controls(&once), Cow::Borrowed(_)),
                        "{s:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn accessors_read_the_fields_and_tainted_follows_the_origin() {
        let mut d = DisplayText::new("x", TextOrigin::Worker);
        assert_eq!(
            (d.text(), d.origin(), d.tainted(), d.truncated()),
            ("x", TextOrigin::Worker, true, false)
        );
        d.tainted = false;
        assert!(
            d.tainted(),
            "worker text is tainted whatever the field says"
        );
        let h = DisplayText::new("x", TextOrigin::Human);
        assert!(!h.tainted());
        let t = TargetRef::new(Kind::Card, "C00042").unwrap();
        assert_eq!((t.kind(), t.id()), (Kind::Card, "C00042"));
    }
}
