//! Plain text at terminal boundaries. Never replay a paste as a sequence of keys.
use regex_lite::Regex;
use std::{borrow::Cow, ops::Range, sync::LazyLock};

pub(crate) fn printable(c: char) -> bool {
    // Keep ZWJ for emoji clusters and ZWNJ for scripts that need it.
    !c.is_control()
        && !matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}' | '\u{200e}' | '\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'
            | '\u{e0000}'..='\u{e007f}')
}

/// Preserve logical lines and tabs. Drop whole control sequences, including
/// their payloads, even for 8-bit introducers and unterminated strings.
pub fn plain(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        let code = match c {
            '\r' => {
                chars.next_if_eq(&'\n');
                out.push('\n');
                continue;
            }
            '\x1b' => match chars.next_if(char::is_ascii) {
                Some('[') => '\u{9b}',
                Some(']') => '\u{9d}',
                Some('P' | 'X' | '^' | '_') => '\u{90}',
                Some(' '..='/') => {
                    while chars.next_if(|c| (' '..='/').contains(c)).is_some() {}
                    chars.next_if(|c| ('0'..='~').contains(c));
                    continue;
                }
                _ => continue,
            },
            c => c,
        };
        match code {
            '\u{9b}' => {
                // CSI has a single final byte in 0x40..=0x7e.
                while chars.next_if(|c| (' '..='?').contains(c)).is_some() {}
                chars.next_if(|c| ('@'..='~').contains(c));
            }
            '\u{90}' | '\u{98}' | '\u{9d}'..='\u{9f}' => {
                while let Some(ch) = chars.next() {
                    if ch == '\u{9c}'
                        || (ch == '\x07' && code == '\u{9d}')
                        || (ch == '\x1b' && chars.next_if_eq(&'\\').is_some())
                    {
                        break;
                    }
                }
            }
            '\n' | '\t' => out.push(code),
            c if printable(c) => out.push(c),
            _ => {}
        }
    }
    out
}

// The TUI never reads login homes or the manager's secret registry. Mask
// recognizable pasted credentials locally, before storing or querying them.
const KEY_START: &str = r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----";
const TOKEN_START: &str =
    r"(?:sk-(?:ant-|proj-|svcacct-|admin-)?|hf_|gh[pousr]_|github_pat_|AIza|ya29\.|1//0)";
const ACCESS_START: &str = r"(?:AKIA|ASIA)";
const HEADER: &str = r#"(?i:(?:(?:proxy-)?authorization|x-(?:goog-)?api-key|api[_-]?key|(?:access|refresh|id)[_-]?token|client[_-]?secret|password|aws_secret_access_key)["']?\s*[:=]\s*["']?(?:(?:basic|bearer|token)\s+)?|bearer\s+)"#;

static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?s:{KEY_START}.*?(?:-----END (?:[A-Z0-9]+ )*PRIVATE KEY-----|\z))|{TOKEN_START}[A-Za-z0-9_.+/=-]{{16,}}|{ACCESS_START}[A-Z0-9]{{16}}|({HEADER})[a-zA-Z0-9._~+/=-]{{8,}}"
    )).expect("fixed credential patterns")
});

/// Stop offering a prefix as soon as the user begins a recognizable credential.
/// Actual redaction still requires a value, so a short label remains editable.
pub(crate) fn private_prefix(text: &str) -> bool {
    static START: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(
            r"{KEY_START}|{HEADER}|(?:^|[^a-zA-Z0-9])(?:{TOKEN_START}|{ACCESS_START})"
        ))
        .expect("fixed credential prefixes")
    });
    START.is_match(text) || SECRET.is_match(text)
}

pub(super) const MASK: &str = "[REDACTED]";

/// Return the full detection and the value it masks. A header like "Bearer "
/// can take part in a match while remaining visible and independently editable.
pub(super) fn credential_ranges(text: &str) -> impl Iterator<Item = (Range<usize>, Range<usize>)> {
    SECRET.captures_iter(text).map(|captures| {
        let whole = captures.get(0).expect("a capture has a whole match");
        let value = captures.get(1).map_or(whole.start(), |header| header.end())..whole.end();
        (whole.range(), value)
    })
}

/// Mask only credentials the splice touches. For deletion, a match must
/// straddle the new seam. Return the exact slice to replace in the joined text.
pub(super) fn redact_splice(text: &str, edit: Range<usize>) -> (Range<usize>, Cow<'_, str>) {
    let mut values = credential_ranges(text)
        .take_while(|(whole, _)| whole.start < edit.end)
        .filter_map(|(whole, value)| (edit.start < whole.end).then_some(value))
        .peekable();
    let Some(first) = values.peek() else {
        let clean = &text[edit.clone()];
        return (edit, Cow::Borrowed(clean));
    };
    let start = edit.start.min(first.start);
    let mut next = start;
    let mut safe = String::new();
    for value in values {
        safe.push_str(&text[next..value.start]);
        safe.push_str(MASK);
        next = value.end;
    }
    let end = next.max(edit.end);
    safe.push_str(&text[next..end]);
    (start..end, Cow::Owned(safe))
}

/// A whole text with every recognizable credential masked.
pub(crate) fn masked(text: &str) -> Cow<'_, str> {
    redact_splice(text, 0..text.len()).1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redact(text: &str) -> Cow<'_, str> {
        masked(text)
    }

    #[test]
    fn terminal_sequences_cannot_round_trip_into_the_clipboard() {
        for sequence in [
            "\x1b[31m",
            "\x1b[201~",
            "\u{9b}2J",
            "\x1b(B",
            "\x1b]52;c;YWJj\x07",
            "\x1b]8;;https://invalid.example\x1b\\",
            "\u{9d}52;c;abc\u{9c}",
            "\x1bPpayload\x1b\\",
            "\x1b_hidden\x1b\\",
            "\u{202e}\0\u{2066}",
        ] {
            let clean = plain(&format!("한{sequence}👩‍💻\r\n\t글\r!"));
            assert_eq!(clean, "한👩‍💻\n\t글\n!");
            assert_eq!(plain(&clean), clean);
        }
        assert_eq!(plain("끝\x1b]52;c;unclosed"), "끝");
        assert_eq!(plain("앞\x1b[1;"), "앞");
        assert_eq!(plain("\x1b한글"), "한글");
    }

    #[test]
    fn completion_stops_before_the_first_value_character_without_masking_the_label() {
        for start in [
            "sk-proj-",
            "AKIA",
            "Bearer ",
            "api_key=",
            "ghp_",
            "password: ",
        ] {
            let mut text = format!("한글 {start}");
            assert!(private_prefix(&text));
            assert_eq!(redact(&text), text);
            for _ in 0..20 {
                text.push('a');
                assert!(private_prefix(&text));
            }
        }
        assert!(!private_prefix("task-7 보류 해제"));
    }

    #[test]
    fn masks_pasted_credentials_after_removing_escapes_without_reading_any_secret() {
        for prefix in [
            "sk-proj-",
            "ghp_",
            "1//0",
            "Bearer ",
            "\"api_key\": \"",
            "authorization: Basic ",
        ] {
            let fake = format!("문장 {prefix}{}\x1b[m{} 끝", "a".repeat(8), "b".repeat(34));
            let kept = if prefix.ends_with('-') || prefix.ends_with('_') || prefix == "1//0" {
                ""
            } else {
                prefix
            };
            assert_eq!(redact(&plain(&fake)), format!("문장 {kept}[REDACTED] 끝"));
        }
        assert_eq!(
            redact("-----BEGIN PRIVATE KEY-----\nfixture\n"),
            "[REDACTED]"
        );
        assert_eq!(redact("let password = input();"), "let password = input();");
    }

    #[test]
    fn deletion_only_masks_a_match_straddling_the_seam_and_keeps_its_header_plain() {
        let header = "Bearer ";
        let secret = "fake".repeat(5);
        let text = format!("{header}{secret}");
        let middle = header.len() + 2;
        let (range, safe) = redact_splice(&text, middle..middle);
        assert_eq!(range, header.len()..text.len());
        assert_eq!(safe, "[REDACTED]");
        for boundary in [0, text.len()] {
            let (range, safe) = redact_splice(&text, boundary..boundary);
            assert_eq!(range, boundary..boundary);
            assert!(matches!(safe, Cow::Borrowed("")));
        }
    }
}
