//! Added lines in a Git patch, following pipeline.parse_added and _cap_lines.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::sync::LazyLock;

use regex::bytes::Regex;

use crate::gitops::glob_text;

pub(super) const MAX_SCAN_CHARS: usize = 4 * 1024 * 1024;

pub(super) struct Lines {
    pub text: Vec<String>,
    /// Only available if every retained line has a new-side number.
    pub numbers: Option<Vec<usize>>,
    pub cut: bool,
    chars: usize,
}

impl Default for Lines {
    fn default() -> Self {
        Self {
            text: Vec::new(),
            numbers: Some(Vec::new()),
            cut: false,
            chars: 0,
        }
    }
}

impl Lines {
    fn push(&mut self, raw: &[u8], number: Option<usize>) {
        if self.cut {
            return;
        }
        let line = String::from_utf8_lossy(raw.strip_suffix(b"\r").unwrap_or(raw));
        // Python counts Unicode characters plus one per line, including the
        // final line even if the file has no trailing newline.
        self.chars += line.chars().count() + 1;
        if self.chars > MAX_SCAN_CHARS {
            self.cut = true;
            return;
        }
        self.text.push(line.into_owned());
        if let Some(n) = number {
            if let Some(numbers) = &mut self.numbers {
                numbers.push(n);
            }
        } else {
            self.numbers = None;
        }
    }
}

fn unquote(quoted: &[u8]) -> Option<Vec<u8>> {
    let mut body = quoted
        .strip_prefix(b"\"")?
        .strip_suffix(b"\"")?
        .iter()
        .copied();
    let mut out = Vec::new();
    while let Some(c) = body.next() {
        if c != b'\\' {
            out.push(c);
            continue;
        }
        out.push(match body.next()? {
            b'a' => 7,
            b'b' => 8,
            b't' => b'\t',
            b'n' => b'\n',
            b'v' => 11,
            b'f' => 12,
            b'r' => b'\r',
            c @ (b'"' | b'\\') => c,
            first @ b'0'..=b'7' => {
                // A quoted byte is exactly three octal digits, modulo 256.
                let mut byte = first - b'0';
                for _ in 0..2 {
                    let digit @ b'0'..=b'7' = body.next()? else {
                        return None;
                    };
                    byte = (byte << 3) | (digit - b'0');
                }
                byte
            }
            _ => return None,
        });
    }
    Some(out)
}

fn diff_name(raw: &[u8]) -> Option<String> {
    let raw = raw.strip_suffix(b"\t").unwrap_or(raw);
    let decoded;
    let path = if raw.starts_with(b"\"") {
        decoded = unquote(raw)?;
        decoded.as_slice()
    } else {
        raw
    };
    Some(glob_text(OsStr::from_bytes(path.strip_prefix(b"b/")?)).into_owned())
}

fn new_start(header: &[u8]) -> Option<usize> {
    static HUNK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^@@ -[0-9]+(?:,[0-9]+)? \+([0-9]+)(?:,[0-9]+)? @@").unwrap());
    std::str::from_utf8(&HUNK.captures(header)?[1])
        .ok()?
        .parse()
        .ok()
}

pub(super) fn parse(diff: &[u8]) -> BTreeMap<String, Lines> {
    let mut out = BTreeMap::new();
    let mut current: Option<&mut Lines> = None;
    let mut in_hunk = false;
    let mut number = None;
    for raw in diff.split(|&c| c == b'\n') {
        if raw.starts_with(b"diff --git ") {
            current = None;
            in_hunk = false;
        } else if raw.starts_with(b"@@") {
            in_hunk = true;
            number = new_start(raw);
        } else if !in_hunk {
            if let Some(header) = raw.strip_prefix(b"+++ ") {
                current = diff_name(header).map(|name| out.entry(name).or_default());
            }
        } else if matches!(raw.first(), Some(b'+' | b' ')) {
            // Once a hunk starts, even "+++ b/..." is content. Neither
            // removed lines nor Git's missing-newline marker advance the count.
            if raw[0] == b'+'
                && let Some(lines) = current.as_deref_mut()
            {
                lines.push(&raw[1..], number);
            }
            number = number.and_then(|n| n.checked_add(1));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_side_numbers_follow_context_and_restart_at_each_hunk() {
        let added = parse(
            b"diff --git a/x b/x\n--- a/x\n+++ b/x\n\
            @@ -1,2 +1,3 @@\n a\n+b\n c\n@@ -10,2 +11,3 @@ function\n d\n-e\n+f\n\
            \\ No newline at end of file\n+g\n\
            diff --git a/y b/y\n+++ b/y\n@@ bogus @@\n+z\n@@ -2 +4 @@\n+later\n",
        );
        assert_eq!(added["x"].numbers.as_deref(), Some([2, 12, 13].as_slice()));
        assert_eq!(added["x"].text, ["b", "f", "g"]);
        assert_eq!(added["y"].numbers, None);
        assert_eq!(added["y"].text, ["z", "later"]);
    }

    #[test]
    fn names_with_spaces_and_quoted_bytes_and_content_that_looks_like_a_header() {
        let added = parse(
            b"+++ b/a b\t\n@@ -1 +1,2 @@\n+++ b/not a header\n+line\r\n\
            diff --git a/q b/q\n+++ \"b/\\303\\244\\t\\\"\\\\.py\"\n@@ -0,0 +1 @@\n+\xff\r\r\n\
            diff --git a/d b/d\n+++ /dev/null\n@@ -1 +0,0 @@\n-deleted\n\
            diff --git a/bin b/bin\nGIT binary patch\nliteral 3\nKcmZ?wn\n\
            diff --git a/mode b/mode\nold mode 100644\nnew mode 100755\n",
        );
        assert_eq!(added.len(), 2);
        assert_eq!(added["a b"].text, ["++ b/not a header", "line"]);
        assert_eq!(added["ä\t\"\\.py"].text, ["\u{fffd}\r"]);
    }

    #[test]
    fn malformed_names_do_not_append_to_the_previous_file() {
        for bad in [
            r#""b/\03""#,
            r#""b/\078""#,
            r#""b/\z""#,
            r#""b/a\""#,
            "\"b/b",
            "a/foo",
        ] {
            let diff = format!("+++ b/good\n+++ {bad}\n@@ -1 +2 @@\n+wrong");
            let added = parse(diff.as_bytes());
            assert_eq!(added.len(), 1);
            assert!(added["good"].text.is_empty());
        }
        assert_eq!(
            unquote(br#""\a\b\v\f\r\n\777""#).unwrap(),
            [7, 8, 11, 12, 13, 10, 255]
        );
    }

    #[test]
    fn cut_only_at_a_whole_line_and_retain_the_numbers_of_the_prefix() {
        let mut lines = Lines {
            chars: MAX_SCAN_CHARS - 2,
            ..Lines::default()
        };
        lines.push("ä".as_bytes(), Some(3));
        assert!(!lines.cut);
        lines.push(b"", None);
        lines.push(b"later", Some(5));
        assert!(lines.cut);
        assert_eq!(lines.text, ["ä"]);
        assert_eq!(lines.numbers, Some(vec![3]));
    }
}
