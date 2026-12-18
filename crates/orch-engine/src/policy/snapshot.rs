//! Bundle hashes and diffs for `orch policy diff|apply` (DESIGN §19.3; port of the v4
//! reference `src/orch/control/snapshot.py`: `bundle_hash`, `diff`).
//!
//! The diff is the reference's to the byte: Python's `difflib.unified_diff` with three lines
//! of context, over `difflib.SequenceMatcher` with no junk function and `autojunk` on. Both
//! are ported here without a crate (PORTING.md §5), so a diff a person read before applying
//! is the one the reference would have shown. Reading a control folder and applying it come
//! in a later part.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use sha2::{Digest, Sha256};

use crate::pystr::py_lines_keepends;

/// A bundle: file name (`policy.toml`, `rubrics/default.md`, ...) to its text.
pub type Files = BTreeMap<String, String>;

/// SHA-256 hex over JSON of the sorted `[name, text]` pairs, as the reference's
/// `json.dumps(..., ensure_ascii=False, separators=(",", ":"))` writes them.
#[must_use]
pub fn bundle_hash(files: &Files) -> String {
    let pairs: Vec<(&String, &String)> = files.iter().collect();
    let canon = serde_json::to_string(&pairs).expect("pairs of strings serialize");
    Sha256::digest(canon.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A unified diff per file, from the applied bundle to the current one, in name order. An
/// added or removed file is diffed against nothing (`/dev/null`). Empty when no line differs;
/// a text that differs only in its line breaks, or an empty file added, shows nothing, as in
/// the reference.
#[must_use]
pub fn diff(applied: Option<&Files>, current: &Files) -> String {
    let none = Files::new();
    let applied = applied.unwrap_or(&none);
    let names: BTreeSet<&String> = applied.keys().chain(current.keys()).collect();
    let mut out = String::new();
    for name in names {
        let (a, b) = (applied.get(name), current.get(name));
        if a == b {
            continue;
        }
        let side = |text: Option<&String>, dir: &str| {
            text.map_or_else(|| "/dev/null".to_string(), |_| format!("{dir}/{name}"))
        };
        unified_diff(
            &lines(a.map_or("", String::as_str)),
            &lines(b.map_or("", String::as_str)),
            &side(a, "applied"),
            &side(b, "current"),
            &mut out,
        );
    }
    out
}

/// `str.splitlines(keepends=True)`, each line ending in `\n` (one is added where missing).
fn lines(text: &str) -> Vec<String> {
    py_lines_keepends(text)
        .into_iter()
        .map(|line| {
            if line.ends_with('\n') {
                line.to_string()
            } else {
                format!("{line}\n")
            }
        })
        .collect()
}

/// Lines of context around a change (`difflib`'s default `n`).
const CONTEXT: usize = 3;

/// `difflib.unified_diff(a, b, fromfile, tofile)`, appended to `out`.
fn unified_diff(a: &[String], b: &[String], from: &str, to: &str, out: &mut String) {
    let groups = grouped_opcodes(&Matcher::new(a, b).opcodes());
    if groups.is_empty() {
        return;
    }
    out.push_str(&format!("--- {from}\n+++ {to}\n"));
    for group in groups {
        let (first, last) = (group[0], group[group.len() - 1]);
        out.push_str(&format!(
            "@@ -{} +{} @@\n",
            range(first.a.0, last.a.1),
            range(first.b.0, last.b.1)
        ));
        for op in group {
            if op.tag == Tag::Equal {
                for line in &a[op.a.0..op.a.1] {
                    out.push(' ');
                    out.push_str(line);
                }
                continue;
            }
            if matches!(op.tag, Tag::Replace | Tag::Delete) {
                for line in &a[op.a.0..op.a.1] {
                    out.push('-');
                    out.push_str(line);
                }
            }
            if matches!(op.tag, Tag::Replace | Tag::Insert) {
                for line in &b[op.b.0..op.b.1] {
                    out.push('+');
                    out.push_str(line);
                }
            }
        }
    }
}

/// `difflib._format_range_unified`: `start,length` counted from one, `start` alone for one
/// line, and an empty range starting at the line before it.
fn range(start: usize, stop: usize) -> String {
    let length = stop - start;
    match length {
        1 => format!("{}", start + 1),
        0 => format!("{start},0"),
        _ => format!("{},{length}", start + 1),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tag {
    Equal,
    Replace,
    Delete,
    Insert,
}

/// One `difflib` opcode: the tag and the ranges of `a` and `b` it covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Op {
    tag: Tag,
    a: (usize, usize),
    b: (usize, usize),
}

/// `SequenceMatcher(None, a, b)` over lines.
struct Matcher<'a> {
    a: &'a [String],
    b: &'a [String],
    /// Where each line of `b` is, without the popular lines.
    b2j: HashMap<&'a str, Vec<usize>>,
}

impl<'a> Matcher<'a> {
    fn new(a: &'a [String], b: &'a [String]) -> Self {
        let mut b2j: HashMap<&str, Vec<usize>> = HashMap::new();
        for (j, line) in b.iter().enumerate() {
            b2j.entry(line.as_str()).or_default().push(j);
        }
        // autojunk: in a `b` of 200 lines or more, a line found more than `n / 100 + 1`
        // times is popular and left out of the index. It can still lengthen a match.
        if b.len() >= 200 {
            let ntest = b.len() / 100 + 1;
            b2j.retain(|_, at| at.len() <= ntest);
        }
        Self { a, b, b2j }
    }

    /// `find_longest_match`: the longest matching block in `a[alo..ahi]` and `b[blo..bhi]`,
    /// the earliest in `a` and then in `b` among the longest, as `(i, j, size)`.
    fn longest_match(
        &self,
        alo: usize,
        ahi: usize,
        blo: usize,
        bhi: usize,
    ) -> (usize, usize, usize) {
        let (mut besti, mut bestj, mut bestsize) = (alo, blo, 0);
        // j2len[j]: the length of the match ending with a[i - 1] and b[j].
        let mut j2len: HashMap<usize, usize> = HashMap::new();
        for i in alo..ahi {
            let mut next = HashMap::new();
            for &j in self
                .b2j
                .get(self.a[i].as_str())
                .map_or(&[][..], Vec::as_slice)
            {
                if j < blo {
                    continue;
                }
                if j >= bhi {
                    break;
                }
                let k = j
                    .checked_sub(1)
                    .and_then(|p| j2len.get(&p))
                    .map_or(0, |k| *k)
                    + 1;
                next.insert(j, k);
                if k > bestsize {
                    (besti, bestj, bestsize) = (i + 1 - k, j + 1 - k, k);
                }
            }
            j2len = next;
        }
        // With no junk function every line is "not junk", popular ones included, so the
        // match grows over equal lines on both sides; difflib's junk passes do nothing.
        while besti > alo && bestj > blo && self.a[besti - 1] == self.b[bestj - 1] {
            (besti, bestj, bestsize) = (besti - 1, bestj - 1, bestsize + 1);
        }
        while besti + bestsize < ahi
            && bestj + bestsize < bhi
            && self.a[besti + bestsize] == self.b[bestj + bestsize]
        {
            bestsize += 1;
        }
        (besti, bestj, bestsize)
    }

    /// `get_matching_blocks`, ending with `(len(a), len(b), 0)`.
    fn matching_blocks(&self) -> Vec<(usize, usize, usize)> {
        let (la, lb) = (self.a.len(), self.b.len());
        let mut queue = vec![(0, la, 0, lb)];
        let mut blocks = Vec::new();
        while let Some((alo, ahi, blo, bhi)) = queue.pop() {
            let (i, j, k) = self.longest_match(alo, ahi, blo, bhi);
            if k > 0 {
                blocks.push((i, j, k));
                if alo < i && blo < j {
                    queue.push((alo, i, blo, j));
                }
                if i + k < ahi && j + k < bhi {
                    queue.push((i + k, ahi, j + k, bhi));
                }
            }
        }
        blocks.sort_unstable();
        // With no junk function a longest match takes in every equal line beside it, so no
        // two blocks touch, and difflib's joining of adjacent blocks has nothing to do.
        debug_assert!(
            blocks
                .windows(2)
                .all(|w| w[0].0 + w[0].2 != w[1].0 || w[0].1 + w[0].2 != w[1].1)
        );
        blocks.push((la, lb, 0));
        blocks
    }

    /// `get_opcodes`.
    fn opcodes(&self) -> Vec<Op> {
        let (mut i, mut j) = (0, 0);
        let mut ops = Vec::new();
        for (ai, bj, size) in self.matching_blocks() {
            let tag = match (i < ai, j < bj) {
                (true, true) => Some(Tag::Replace),
                (true, false) => Some(Tag::Delete),
                (false, true) => Some(Tag::Insert),
                (false, false) => None,
            };
            if let Some(tag) = tag {
                ops.push(Op {
                    tag,
                    a: (i, ai),
                    b: (j, bj),
                });
            }
            (i, j) = (ai + size, bj + size);
            if size > 0 {
                ops.push(Op {
                    tag: Tag::Equal,
                    a: (ai, i),
                    b: (bj, j),
                });
            }
        }
        ops
    }
}

/// `get_grouped_opcodes(3)`: hunks with up to three lines of context, a run of more than six
/// equal lines splitting two hunks; none when nothing changed.
fn grouped_opcodes(ops: &[Op]) -> Vec<Vec<Op>> {
    let mut codes = ops.to_vec();
    if codes.is_empty() {
        codes.push(Op {
            tag: Tag::Equal,
            a: (0, 1),
            b: (0, 1),
        });
    }
    let n = CONTEXT;
    if let Some(first) = codes.first_mut().filter(|op| op.tag == Tag::Equal) {
        first.a.0 = first.a.0.max(first.a.1.saturating_sub(n));
        first.b.0 = first.b.0.max(first.b.1.saturating_sub(n));
    }
    if let Some(last) = codes.last_mut().filter(|op| op.tag == Tag::Equal) {
        last.a.1 = last.a.1.min(last.a.0 + n);
        last.b.1 = last.b.1.min(last.b.0 + n);
    }
    let mut groups = Vec::new();
    let mut group = Vec::new();
    for mut op in codes {
        if op.tag == Tag::Equal && op.a.1 - op.a.0 > 2 * n {
            group.push(Op {
                tag: Tag::Equal,
                a: (op.a.0, op.a.1.min(op.a.0 + n)),
                b: (op.b.0, op.b.1.min(op.b.0 + n)),
            });
            groups.push(std::mem::take(&mut group));
            op.a.0 = op.a.0.max(op.a.1 - n);
            op.b.0 = op.b.0.max(op.b.1 - n);
        }
        group.push(op);
    }
    if !(group.is_empty() || group.len() == 1 && group[0].tag == Tag::Equal) {
        groups.push(group);
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(pairs: &[(&str, &str)]) -> Files {
        pairs
            .iter()
            .map(|(n, t)| ((*n).to_string(), (*t).to_string()))
            .collect()
    }

    fn one(name: &str, a: &str, b: &str) -> String {
        diff(Some(&files(&[(name, a)])), &files(&[(name, b)]))
    }

    // Expected texts are the reference's output for the same bundles.
    #[test]
    fn diffs_are_the_references() {
        assert_eq!(
            one("policy.toml", "a\nb\nc\n", "a\nx\nc\n"),
            "--- applied/policy.toml\n+++ current/policy.toml\n@@ -1,3 +1,3 @@\n a\n-b\n+x\n c\n"
        );
        let numbered = |marked: &[usize]| -> String {
            (1..=20)
                .map(|i| {
                    if marked.contains(&i) {
                        format!("{i}!\n")
                    } else {
                        format!("{i}\n")
                    }
                })
                .collect()
        };
        assert_eq!(
            one("r.md", &numbered(&[]), &numbered(&[2, 10, 19])),
            "--- applied/r.md\n+++ current/r.md\n@@ -1,5 +1,5 @@\n 1\n-2\n+2!\n 3\n 4\n 5\n\
             @@ -7,7 +7,7 @@\n 7\n 8\n 9\n-10\n+10!\n 11\n 12\n 13\n\
             @@ -16,5 +16,5 @@\n 16\n 17\n 18\n-19\n+19!\n 20\n"
        );
        assert_eq!(
            diff(
                Some(&files(&[("gone.md", "old\n"), ("same.md", "s\n")])),
                &files(&[("same.md", "s\n"), ("new.md", "n1\nn2"), ("empty.md", "")])
            ),
            "--- applied/gone.md\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n\
             --- /dev/null\n+++ current/new.md\n@@ -0,0 +1,2 @@\n+n1\n+n2\n"
        );
        assert_eq!(
            diff(None, &files(&[("policy.toml", "x = 1\r\ny = 2")])),
            "--- /dev/null\n+++ current/policy.toml\n@@ -0,0 +1,2 @@\n+x = 1\r\n+y = 2\n"
        );
        // Only the line breaks differ, and every line ends in "\n" once split.
        assert_eq!(one("p", "a\rb\x0bc", "a\r\nb\x0bc\n"), "");
        assert_eq!(diff(None, &Files::new()), "");
    }

    #[test]
    fn popular_lines_do_not_anchor_a_match_in_200_lines() {
        // a: "}" `count` times; b: `unique` other lines, then "}" `count` times.
        let removed = |unique: usize, count: usize| {
            let closing = vec!["}\n".to_string(); count];
            let mut b: Vec<String> = (0..unique).map(|i| format!("u{i}\n")).collect();
            b.extend(closing.clone());
            let mut out = String::new();
            unified_diff(&closing, &b, "f", "t", &mut out);
            let minus = out
                .lines()
                .filter(|l| l.starts_with('-') && !l.starts_with("---"))
                .count();
            (out.lines().nth(2).map(str::to_string), minus)
        };
        // Four times in 200 lines, more than 200 / 100 + 1: not indexed, all replaced.
        assert_eq!(removed(196, 4), (Some("@@ -1,4 +1,200 @@".into()), 4));
        // Three times in 200 lines: still indexed, so all three match.
        assert_eq!(removed(197, 3), (Some("@@ -1,3 +1,200 @@".into()), 0));
        // Four times in 199 lines: no autojunk below 200 lines.
        assert_eq!(removed(195, 4), (Some("@@ -1,3 +1,198 @@".into()), 0));
    }

    #[test]
    fn hashes_are_the_references() {
        assert_eq!(
            bundle_hash(&files(&[("a.md", "\"\\\x01\x7f\u{AC12}\n\t"), ("b", "")])),
            "a44d9113350b8ef3ceb1624f4115a3dc468707531ea2188bfd37b993c736368a"
        );
        assert_eq!(
            bundle_hash(&Files::new()),
            "4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945"
        );
    }
}
