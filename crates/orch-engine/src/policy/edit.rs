//! One value of a control file changed in its text (DESIGN §23.3: the settings screen writes
//! `policy.toml`, then applies it as `orch policy apply` does).
//!
//! [`set`] writes `[section] key = value` into a TOML text and keeps everything else as the
//! person wrote it, comments and order included. A key that is there gets its value replaced
//! where it stands. A missing key goes on the line after its section's `[section]` header, and
//! a missing section goes at the end of the text as a new `[section]`.
//!
//! [`set_in`] does the same under a table path such as `[parser.pins]`, and also takes a key
//! away: the key's line goes when nothing else is on it.
//!
//! The text is read back after the edit and must equal the old table with that one value set.
//! When it does not, or when the section is written another way (an inline table, dotted keys),
//! the whole table is written out again instead: still the same values, but without the
//! comments and in the serializer's order. [`Edited::kept_layout`] says which happened.

use std::fmt;
use std::ops::Range;

use toml::de::{DeTable, DeValue};
use toml::{Table, Value};

/// The text after [`set`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edited {
    pub text: String,
    /// The text is the old one with one value written in; otherwise it was written out again.
    pub kept_layout: bool,
}

/// Why [`set`] wrote nothing.
#[derive(Debug)]
pub enum EditError {
    /// The text is not TOML.
    Parse(toml::de::Error),
    /// `section` is there but is not a table.
    NotATable { section: String },
    /// Not even the text written out again reads back as the table it should be (a value
    /// TOML cannot compare to itself, such as `nan`).
    NoRoundTrip,
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(e) => write!(f, "not TOML: {e}"),
            Self::NotATable { section } => write!(f, "{section} is not a table"),
            Self::NoRoundTrip => write!(f, "the edited text does not read back"),
        }
    }
}

impl std::error::Error for EditError {}

/// `text` with `[section] key = value`. `section` and `key` are bare keys.
///
/// # Errors
/// [`EditError`]: `text` is not TOML, `section` is another kind of value, or the result does
/// not read back.
pub fn set(text: &str, section: &str, key: &str, value: &Value) -> Result<Edited, EditError> {
    set_in(text, &[section], key, Some(value))
}

/// `text` with `key = value` in the table at `tables` (`["parser", "pins"]` is
/// `[parser.pins]`), or without `key` when `value` is `None`. Taking away a key that is not
/// there leaves the text as it is. All names are bare keys, and `tables` is not empty.
///
/// # Errors
/// As [`set`]; [`EditError::NotATable`] names the first of `tables` that is another kind of
/// value.
pub fn set_in(
    text: &str,
    tables: &[&str],
    key: &str,
    value: Option<&Value>,
) -> Result<Edited, EditError> {
    let old: Table = toml::from_str(text).map_err(EditError::Parse)?;
    let want = wanted(old, tables, key, value)?;
    finish(in_place(text, tables, key, value), &want)
}

/// `old` with the edit made.
fn wanted(
    mut old: Table,
    tables: &[&str],
    key: &str,
    value: Option<&Value>,
) -> Result<Table, EditError> {
    let mut table = &mut old;
    for (i, name) in tables.iter().enumerate() {
        if value.is_none() && !table.contains_key(*name) {
            return Ok(old);
        }
        let entry = table
            .entry((*name).to_owned())
            .or_insert_with(|| Value::Table(Table::new()));
        let Value::Table(next) = entry else {
            return Err(EditError::NotATable {
                section: tables[..=i].join("."),
            });
        };
        table = next;
    }
    match value {
        Some(v) => {
            table.insert(key.to_owned(), v.clone());
        }
        None => {
            table.remove(key);
        }
    }
    Ok(old)
}

/// The edit in the text when it reads back as `want`, else `want` written out again.
fn finish(edited: Option<String>, want: &Table) -> Result<Edited, EditError> {
    if let Some(edited) = edited
        && reads_as(&edited, want)
    {
        return Ok(Edited {
            text: edited,
            kept_layout: true,
        });
    }
    let whole = toml::to_string(want).map_err(|_| EditError::NoRoundTrip)?;
    if reads_as(&whole, want) {
        Ok(Edited {
            text: whole,
            kept_layout: false,
        })
    } else {
        Err(EditError::NoRoundTrip)
    }
}

fn reads_as(text: &str, want: &Table) -> bool {
    toml::from_str::<Table>(text).is_ok_and(|t| t == *want)
}

/// The entry `name` of `table`.
fn entry<'t, 'i>(
    table: &'t DeTable<'i>,
    name: &str,
) -> Option<(
    &'t toml::Spanned<toml::de::DeString<'i>>,
    &'t toml::Spanned<DeValue<'i>>,
)> {
    table.iter().find(|(k, _)| &**k.get_ref() == name)
}

/// The edit in the text itself, or `None` when the tables are not written in a way it knows.
fn in_place(text: &str, tables: &[&str], key: &str, value: Option<&Value>) -> Option<String> {
    let doc = DeTable::parse(text).ok()?;
    let mut entries = doc.get_ref();
    let mut table = None;
    for name in tables {
        let Some((_, found)) = entry(entries, name) else {
            // Nothing to take away; a value goes in a new table at the end.
            let Some(value) = value else {
                return Some(text.to_owned());
            };
            let mut out = text.to_owned();
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("[{}]\n{key} = {value}\n", tables.join(".")));
            return Some(out);
        };
        let DeValue::Table(inner) = found.get_ref() else {
            return None;
        };
        entries = inner;
        table = Some(found);
    }
    let table = table?;
    let value = match (entry(entries, key), value) {
        (Some((_, v)), Some(value)) => {
            // Replacing a multi-line value (such as an array) that holds an interior `#`
            // comment would drop that comment: fall back so the caller sees `kept_layout = false`.
            if has_toml_comment(&text[v.span()]) {
                return None;
            }
            let mut out = text.to_owned();
            out.replace_range(v.span(), &value.to_string());
            return Some(out);
        }
        (Some((k, v)), None) => return without_line(text, k.span(), v.span()),
        (None, None) => return Some(text.to_owned()),
        (None, Some(value)) => value,
    };
    // A `[section]` header: the table's span is the header's.
    let header = table.span();
    if !text[header.clone()].starts_with('[') {
        return None;
    }
    let line = format!("{key} = {value}\n");
    let mut out = text.to_owned();
    match text[header.end..].find('\n') {
        Some(n) => out.insert_str(header.end + n + 1, &line),
        None => {
            out.push('\n');
            out.push_str(&line);
        }
    }
    Some(out)
}

/// Whether `slice` (a TOML value span) contains a `#` comment outside any TOML string literal.
fn has_toml_comment(slice: &str) -> bool {
    let b = slice.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'#' => return true,
            b'"' if b[i..].starts_with(b"\"\"\"") => {
                i += 3;
                while i < b.len() {
                    if b[i] == b'\\' {
                        i += 2;
                    } else if b[i..].starts_with(b"\"\"\"") {
                        i += 3;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'\'' if b[i..].starts_with(b"'''") => {
                i += 3;
                while i < b.len() {
                    if b[i..].starts_with(b"'''") {
                        i += 3;
                        break;
                    }
                    i += 1;
                }
            }
            b'"' => {
                i += 1;
                while i < b.len() {
                    if b[i] == b'\\' {
                        i += 2;
                    } else if b[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'\'' => {
                i += 1;
                while i < b.len() {
                    if b[i] == b'\'' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    false
}

/// `text` without the line of the key at `key` and its value at `value`, when nothing but a
/// comment shares that line.
fn without_line(text: &str, key: Range<usize>, value: Range<usize>) -> Option<String> {
    let start = text[..key.start].rfind('\n').map_or(0, |n| n + 1);
    if !text[start..key.start].trim().is_empty() {
        return None;
    }
    let end = text[value.end..]
        .find('\n')
        .map_or(text.len(), |n| value.end + n + 1);
    let rest = text[value.end..end].trim();
    if !(rest.is_empty() || rest.starts_with('#')) {
        return None;
    }
    let mut out = text.to_owned();
    out.replace_range(start..end, "");
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn str_value(s: &str) -> Value {
        Value::String(s.to_owned())
    }

    fn kept(text: &str, section: &str, key: &str, value: &Value) -> String {
        let got = set(text, section, key, value).unwrap();
        assert!(got.kept_layout, "{text:?} -> {:?}", got.text);
        got.text
    }

    const TEMPLATE: &str = include_str!("../../templates/control/policy.toml");

    #[test]
    fn a_value_that_is_there_changes_where_it_stands() {
        // The template holds a 20% reserve (§32.2): set it to 30.
        let got = kept(TEMPLATE, "quota", "human_reserve_pct", &Value::Integer(30));
        let line = |t: &str| {
            t.lines()
                .find(|l| l.starts_with("human_reserve_pct"))
                .unwrap()
                .to_owned()
        };
        assert_eq!(
            line(&got),
            line(TEMPLATE).replacen("= 20 ", "= 30 ", 1),
            "the comment stays"
        );
        assert_eq!(
            got.replacen("= 30 ", "= 20 ", 1),
            TEMPLATE,
            "nothing else moves"
        );
        // Every kind of value a setting takes, and the forms a key can have.
        for (text, section, key, value, want) in [
            (
                "[ui]\nmouse = true # m\n",
                "ui",
                "mouse",
                Value::Boolean(false),
                "[ui]\nmouse = false # m\n",
            ),
            (
                "[credits]\napi_daily_cap_usd = 5.0\n",
                "credits",
                "api_daily_cap_usd",
                Value::Float(10.0),
                "[credits]\napi_daily_cap_usd = 10.0\n",
            ),
            (
                "[run]\nmode = 'foreground'\n",
                "run",
                "mode",
                str_value("unattended"),
                "[run]\nmode = \"unattended\"\n",
            ),
            (
                "[quota]\nsave_order = []\n",
                "quota",
                "save_order",
                Value::Array(vec![str_value("google"), str_value("anthropic")]),
                "[quota]\nsave_order = [\"google\", \"anthropic\"]\n",
            ),
            (
                "quota.human_reserve_pct = 0 # c\n[ui]\n",
                "quota",
                "human_reserve_pct",
                Value::Integer(30),
                "quota.human_reserve_pct = 30 # c\n[ui]\n",
            ),
            (
                "quota = { human_reserve_pct = 0, a = 1 }\n",
                "quota",
                "human_reserve_pct",
                Value::Integer(10),
                "quota = { human_reserve_pct = 10, a = 1 }\n",
            ),
            (
                "[ui]\nlocale = \"ko\"\n",
                "ui",
                "locale",
                str_value("say \"hi\"\\"),
                "[ui]\nlocale = 'say \"hi\"\\'\n",
            ),
        ] {
            assert_eq!(kept(text, section, key, &value), want, "{text:?}");
        }
    }

    #[test]
    fn a_missing_key_goes_under_its_header_and_a_missing_section_at_the_end() {
        for (text, section, key, value, want) in [
            (
                "[ui]\nintent_enabled = true\n",
                "ui",
                "locale",
                str_value("ko"),
                "[ui]\nlocale = \"ko\"\nintent_enabled = true\n",
            ),
            (
                "[ui] # screen\r\nmouse = true\r\n",
                "ui",
                "locale",
                str_value("en"),
                "[ui] # screen\r\nlocale = \"en\"\nmouse = true\r\n",
            ),
            (
                "[ui]",
                "ui",
                "locale",
                str_value("ko"),
                "[ui]\nlocale = \"ko\"\n",
            ),
            (
                "[quota.sub]\nx = 1\n[quota]\na = 1\n",
                "quota",
                "b",
                Value::Integer(2),
                "[quota.sub]\nx = 1\n[quota]\nb = 2\na = 1\n",
            ),
            (
                "[quota]\na = 1\n",
                "run",
                "mode",
                str_value("unattended"),
                "[quota]\na = 1\n\n[run]\nmode = \"unattended\"\n",
            ),
            (
                "a = 1",
                "run",
                "mode",
                str_value("foreground"),
                "a = 1\n\n[run]\nmode = \"foreground\"\n",
            ),
            (
                "",
                "run",
                "mode",
                str_value("foreground"),
                "[run]\nmode = \"foreground\"\n",
            ),
        ] {
            assert_eq!(kept(text, section, key, &value), want, "{text:?}");
        }
        let got = kept(TEMPLATE, "seed", "guardrails", &str_value("light"));
        assert_eq!(got, format!("{TEMPLATE}\n[seed]\nguardrails = \"light\"\n"));
    }

    #[test]
    fn a_section_written_another_way_is_written_out_again() {
        for (text, section, key, value) in [
            // An inline table cannot take another key from outside it.
            ("quota = { a = 1 } # q\n", "quota", "b", Value::Integer(2)),
            // Only dotted keys, and only a sub-table's header: no `[quota]` line to go under.
            ("quota.a = 1\n", "quota", "b", Value::Integer(2)),
            ("[quota.sub]\nx = 1\n", "quota", "b", Value::Integer(2)),
        ] {
            let got = set(text, section, key, &value).unwrap();
            assert!(!got.kept_layout, "{text:?}");
            let mut want: Table = toml::from_str(text).unwrap();
            want[section]
                .as_table_mut()
                .unwrap()
                .insert(key.to_owned(), value.clone());
            assert_eq!(
                toml::from_str::<Table>(&got.text).unwrap(),
                want,
                "{text:?}"
            );
        }
    }

    #[test]
    fn only_a_header_takes_a_new_key_in_the_text() {
        let two = Value::Integer(2);
        for text in [
            "quota.a = 1\n",
            "quota = { a = 1 }\n",
            "[quota.sub]\nx = 1\n",
            "quota = 5\n",
        ] {
            assert_eq!(
                in_place(text, &["quota"], "b", Some(&two)),
                None,
                "{text:?}"
            );
        }
        assert_eq!(
            in_place("[quota]\n", &["quota"], "b", Some(&two)).as_deref(),
            Some("[quota]\nb = 2\n")
        );
    }

    #[test]
    fn an_edit_that_does_not_read_back_is_not_kept() {
        let want: Table = toml::from_str("[ui]\nlocale = \"ko\"\n").unwrap();
        // The edit would put the key under another table.
        let wrong = "[ui.sub]\nlocale = \"ko\"\n".to_owned();
        let got = finish(Some(wrong), &want).unwrap();
        assert!(!got.kept_layout);
        assert_eq!(toml::from_str::<Table>(&got.text).unwrap(), want);
        let right = "[ui] # kept\nlocale = \"ko\"\n".to_owned();
        assert_eq!(
            finish(Some(right.clone()), &want).unwrap(),
            Edited {
                text: right,
                kept_layout: true,
            }
        );
    }

    #[test]
    fn what_cannot_be_written_writes_nothing() {
        let one = Value::Integer(1);
        assert!(matches!(
            set("[quota\n", "quota", "a", &one),
            Err(EditError::Parse(_))
        ));
        for text in ["quota = 5\n", "[[quota]]\na = 1\n"] {
            assert!(
                matches!(set(text, "quota", "a", &one), Err(EditError::NotATable { section }) if section == "quota"),
                "{text:?}"
            );
        }
        // `nan` is not equal to itself, so no text reads back as the table.
        assert!(matches!(
            set("x = nan\n", "quota", "a", &one),
            Err(EditError::NoRoundTrip)
        ));
        assert_eq!(
            EditError::NoRoundTrip.to_string(),
            "the edited text does not read back"
        );
    }

    fn pins(text: &str, role: &str, value: Option<&str>) -> Edited {
        let value = value.map(str_value);
        set_in(text, &["parser", "pins"], role, value.as_ref()).unwrap()
    }

    #[test]
    fn a_key_under_a_table_path_is_set_where_it_stands_or_under_its_header() {
        for (text, role, id, want) in [
            (
                "[parser.pins]\nbuild = \"a\" # b\n",
                "build",
                "c",
                "[parser.pins]\nbuild = \"c\" # b\n",
            ),
            (
                "[parser.pins]\nbuild = \"a\"\n",
                "verify",
                "v",
                "[parser.pins]\nverify = \"v\"\nbuild = \"a\"\n",
            ),
            (
                "[parser]\nenabled = true\n",
                "build",
                "c",
                "[parser]\nenabled = true\n\n[parser.pins]\nbuild = \"c\"\n",
            ),
            (
                "[ui]\n",
                "build",
                "c",
                "[ui]\n\n[parser.pins]\nbuild = \"c\"\n",
            ),
            (
                "[parser]\npins = { build = \"a\" }\n",
                "build",
                "c",
                "[parser]\npins = { build = \"c\" }\n",
            ),
        ] {
            let got = pins(text, role, Some(id));
            assert!(got.kept_layout, "{text:?}");
            assert_eq!(got.text, want, "{text:?}");
        }
        // No header to go under: written out again, with the same values.
        let got = pins("[parser]\npins = { build = \"a\" }\n", "verify", Some("v"));
        assert!(!got.kept_layout);
        assert_eq!(
            toml::from_str::<Table>(&got.text).unwrap(),
            toml::from_str::<Table>("[parser.pins]\nbuild = \"a\"\nverify = \"v\"\n").unwrap()
        );
    }

    #[test]
    fn a_key_taken_away_takes_its_line_with_it() {
        for (text, want) in [
            (
                "[parser.pins]\nbuild = \"a\" # b\nverify = \"v\"\n",
                "[parser.pins]\nverify = \"v\"\n",
            ),
            (
                "[parser.pins]\nverify = \"v\"\n  build = \"a\"",
                "[parser.pins]\nverify = \"v\"\n",
            ),
            (
                "[parser.pins]\r\nbuild = 'a'\r\nverify = 'v'\r\n",
                "[parser.pins]\r\nverify = 'v'\r\n",
            ),
            // Nothing to take away.
            (
                "[parser.pins]\nverify = \"v\"\n",
                "[parser.pins]\nverify = \"v\"\n",
            ),
            (
                "[parser]\nenabled = true # e\n",
                "[parser]\nenabled = true # e\n",
            ),
            ("", ""),
        ] {
            let got = pins(text, "build", None);
            assert!(got.kept_layout, "{text:?}");
            assert_eq!(got.text, want, "{text:?}");
        }
        // A key that shares its line, or is written as a dotted key: written out again.
        for text in [
            "[parser]\npins = { build = \"a\", verify = \"v\" }\n",
            "[parser]\npins.build = \"a\"\npins.verify = \"v\"\n",
        ] {
            let got = pins(text, "build", None);
            assert!(!got.kept_layout, "{text:?}");
            assert_eq!(
                toml::from_str::<Table>(&got.text).unwrap(),
                toml::from_str::<Table>("[parser.pins]\nverify = \"v\"\n").unwrap(),
                "{text:?}"
            );
        }
        assert_eq!(without_line("a = 1, b = 2\n", 0..1, 4..5), None);
        assert_eq!(without_line("x a = 1\n", 2..3, 6..7), None);
    }

    #[test]
    fn a_table_on_the_path_that_is_not_a_table_writes_nothing() {
        let one = Value::Integer(1);
        for (text, section) in [
            ("parser = 5\n", "parser"),
            ("[parser]\npins = 5\n", "parser.pins"),
        ] {
            assert!(
                matches!(set_in(text, &["parser", "pins"], "a", Some(&one)), Err(EditError::NotATable { section: s }) if s == section),
                "{text:?}"
            );
        }
        // Taking a key out of a table that is not there changes nothing.
        let got = set_in("[ui]\n", &["parser", "pins"], "a", None).unwrap();
        assert_eq!(
            got,
            Edited {
                text: "[ui]\n".into(),
                kept_layout: true
            }
        );
    }
}
