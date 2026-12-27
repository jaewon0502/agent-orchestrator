//! Whole-module Python checks for the non-executing stage (PORTING.md §6.1 (나)).
//! The ast part of the reference's `static.scan`, over Ruff's parser: only findings on
//! added lines count, and a line rule that already reported the same finding is not
//! repeated, as in the reference. Parsing and the rules run on a thread of their own
//! with a large stack, since both recurse once per level of nesting.

mod encoding;
pub(super) mod functions;
mod hits;
mod index;
pub(super) mod reading;
mod source;
mod tables;
mod tree;

use std::collections::{HashMap, HashSet};
use std::os::unix::ffi::OsStrExt;

use super::added::MAX_SCAN_CHARS;
use super::line_checks;
use super::pytest_collect::PytestCollect;
use crate::gitops::{Canonical, CanonicalError, EXEC_MODE, FILE_MODE};
use crate::pystr::{py_lines, py_rstrip};
use crate::{protected, testfiles};
use encoding::Codec;

/// Most bytes of the tree's other Python files read for the repository module index, in
/// tree order. A file past it reads as unreadable, which the reference counts (strict).
const INDEX_BYTES: usize = 16 * MAX_SCAN_CHARS;
/// The binary sniff of `Canonical.blob_text`, which the reference's repository reader
/// applies to the index's files.
const BINARY_SNIFF: usize = 8000;
/// The stack of the thread that parses and checks. The parser and the rules take a few
/// kilobytes per level of nesting, and `source::parse` refuses deeper files first.
const STACK: usize = 64 << 20;

/// A changed Python file after the line scan, as `pipeline.nonexec_stage` hands it to
/// `static.scan`.
#[derive(Debug, PartialEq, Eq)]
pub struct PythonFile {
    pub(super) path: String,
    /// The blob's bytes.
    pub(super) raw: Vec<u8>,
    /// The added lines (none for a mode-only change), or the whole file's lines when the
    /// diff showed no hunk (`diff` false).
    pub(super) lines: Vec<String>,
    pub(super) diff: bool,
    /// New-side numbers of `lines`, when every one has one.
    pub(super) numbers: Option<Vec<usize>>,
}

/// Whether the line rules read `raw` as Python does when they read it as UTF-8: the
/// encoding `tokenize.detect_encoding` finds is UTF-8, or Python refuses the file (the
/// reference then scans the bytes undecoded).
pub(super) fn reads_as_utf8(raw: &[u8]) -> bool {
    matches!(
        encoding::detect(raw),
        None | Some(Codec::Utf8 | Codec::Utf8Sig)
    )
}

/// The failure codes the whole-module checks add for `files`.
///
/// # Errors
/// Git failures, which do not count against the worker.
pub(super) fn inspect(
    git: &Canonical,
    tree: &str,
    files: &[PythonFile],
    acceptance: &[String],
    ids: &[String],
    collect: &PytestCollect,
) -> Result<Vec<&'static str>, CanonicalError> {
    let entries = git.ls_tree(tree)?;
    let paths: Vec<&[u8]> = entries.keys().map(|p| p.as_bytes()).collect();
    let local = repo_module_names(&paths);
    let jobs: Vec<Job<'_>> = files
        .iter()
        .map(|f| {
            let hijack =
                protected::is_import_hijack::<_, &str>(&f.path, true, &collect.plugins, None);
            Job {
                file: f,
                product: !testfiles::is_test_file(&f.path, &collect.test_roots)
                    && !hijack
                    && !protected::matches_any(&f.path, acceptance, true),
                hijack,
                imports_product: protected::matches_any(&f.path, &collect.imports_product, false),
            }
        })
        .collect();
    // pipeline._repo_source is there only when the test config imports product files.
    let mut blobs: HashMap<&[u8], Vec<u8>> = HashMap::new();
    if !collect.imports_product.is_empty() && jobs.iter().any(|j| j.product && j.imports_product) {
        let wanted: Vec<(&[u8], &str)> = entries
            .iter()
            .filter(|(path, e)| {
                matches!(e.mode.as_str(), FILE_MODE | EXEC_MODE)
                    && path.as_bytes().ends_with(b".py")
            })
            .map(|(path, e)| (path.as_bytes(), e.oid.as_str()))
            .collect();
        let oids: Vec<&str> = wanted.iter().map(|w| w.1).collect();
        let mut left = INDEX_BYTES;
        git.blob_bytes(&oids, MAX_SCAN_CHARS as u64, |i, data| {
            let Some(data) = data else { return Ok(()) };
            if data.len() > left {
                left = 0;
                return Ok(());
            }
            left -= data.len();
            blobs.insert(wanted[i].0, data.to_vec());
            Ok(())
        })?;
        let index = Some((&paths[..], &blobs));
        return Ok(on_big_stack(|| {
            check_all(&jobs, &local, index, acceptance, ids, collect)
        }));
    }
    Ok(on_big_stack(|| {
        check_all(&jobs, &local, None, acceptance, ids, collect)
    }))
}

struct Job<'a> {
    file: &'a PythonFile,
    product: bool,
    hijack: bool,
    imports_product: bool,
}

type IndexSource<'a> = Option<(&'a [&'a [u8]], &'a HashMap<&'a [u8], Vec<u8>>)>;

fn on_big_stack<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|s| {
        let handle = std::thread::Builder::new()
            .name("python-checks".into())
            .stack_size(STACK)
            .spawn_scoped(s, work)
            .expect("spawn the Python checks thread");
        match handle.join() {
            Ok(out) => out,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
}

fn check_all(
    jobs: &[Job<'_>],
    local: &HashSet<String>,
    index: IndexSource<'_>,
    acceptance: &[String],
    ids: &[String],
    collect: &PytestCollect,
) -> Vec<&'static str> {
    let index = index.map(|(paths, blobs)| {
        let blobs: HashMap<Vec<u8>, Vec<u8>> =
            blobs.iter().map(|(p, d)| (p.to_vec(), d.clone())).collect();
        let read = move |path: &[u8]| {
            let data = blobs.get(path)?;
            if data[..data.len().min(BINARY_SNIFF)].contains(&0) {
                return None;
            }
            parse_bytes(data)
        };
        index::ModuleIndex::new(paths.iter().copied(), local.clone(), Box::new(read))
    });
    let mut out = Vec::new();
    for job in jobs {
        check_one(
            job,
            local,
            index.as_ref(),
            (acceptance, ids),
            collect,
            &mut out,
        );
    }
    out
}

/// `ast.parse(data)`: decode as Python's own tokenizer does, then parse; None where
/// Python raises.
fn parse_bytes(data: &[u8]) -> Option<tree::Tree> {
    let text = encoding::decode_strict(data, encoding::for_parse(data)?)?;
    let module = source::parse(&text)?;
    tree::build(&module, &text)
}

/// `static.scan`'s ast part for one changed file, then the line rules' de-duplication of
/// `pipeline.nonexec_stage`.
fn check_one(
    job: &Job<'_>,
    local: &HashSet<String>,
    index: Option<&index::ModuleIndex>,
    (acceptance, ids): (&[String], &[String]),
    collect: &PytestCollect,
    out: &mut Vec<&'static str>,
) {
    let file = job.file;
    let decoded;
    let (text, lines, diff) = match encoding::detect(&file.raw) {
        // P1a-DEFAULT (PORTING.md §6.1): an encoding other than UTF-8, Latin-1 and ASCII
        // is not decoded here; such a file counts as one that does not parse.
        Some(Codec::Other) => {
            out.push("python_unparsable");
            return;
        }
        Some(codec @ (Codec::Latin1 | Codec::Ascii)) => {
            let text = encoding::decode_lossy(&file.raw, codec).unwrap_or_default();
            decoded = py_lines(&text)
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            // The decoded lines are the whole file, so no diff numbers apply to them.
            out.extend(line_checks::scan(
                &file.path,
                &decoded,
                None,
                acceptance,
                ids,
                &collect.test_roots,
                &collect.plugins,
            ));
            (text, &decoded, false)
        }
        _ => (
            String::from_utf8_lossy(&file.raw).into_owned(),
            &file.lines,
            file.diff,
        ),
    };
    if job.hijack {
        return;
    }
    let Some(tree) = parse_bytes(&file.raw) else {
        if job.product {
            out.push("python_unparsable");
        } else {
            // A test file that does not parse gets the runner's line rules instead.
            out.extend(
                line_checks::python_keys(lines, true)
                    .into_iter()
                    .map(|_| "tripwire"),
            );
        }
        return;
    };
    let cx = hits::Context {
        product: job.product,
        local,
        imports_product: job.imports_product,
        index,
        path: file.path.as_bytes(),
    };
    let found = hits::python_hits(&tree, &cx);
    let added: Option<HashSet<usize>> = diff.then(|| match &file.numbers {
        Some(numbers) if !text.replace("\r\n", "").contains('\r') => {
            numbers.iter().copied().collect()
        }
        _ => added_line_numbers(&text, &file.lines),
    });
    let mut keys: Vec<&'static str> = Vec::new();
    for h in found {
        let counts = added
            .as_ref()
            .is_none_or(|lines| (h.line..=h.end).any(|n| lines.contains(&n)));
        if counts && !keys.contains(&h.key) {
            keys.push(h.key);
        }
    }
    let seen: HashSet<&str> = if job.product {
        line_checks::python_keys(lines, false).into_iter().collect()
    } else {
        HashSet::new()
    };
    out.extend(
        keys.into_iter()
            .filter(|k| !seen.contains(k))
            .map(|_| "tripwire"),
    );
}

/// Python's own line splitting: "\r\n", "\r" and "\n" end a line.
fn split_newlines(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = Some(text);
    std::iter::from_fn(move || {
        let t = rest?;
        match t.find(['\r', '\n']) {
            Some(i) => {
                let skip = if t[i..].starts_with("\r\n") { 2 } else { 1 };
                rest = Some(&t[i + skip..]);
                Some(&t[..i])
            }
            None => {
                rest = None;
                Some(t)
            }
        }
    })
}

/// `_added_line_numbers`: 1-based numbers of the lines of `text` that are added lines.
fn added_line_numbers(text: &str, added: &[String]) -> HashSet<usize> {
    let wanted: HashSet<&str> = added
        .iter()
        .flat_map(|line| split_newlines(line))
        .map(py_rstrip)
        .collect();
    split_newlines(text)
        .enumerate()
        .filter(|(_, line)| wanted.contains(py_rstrip(line)))
        .map(|(n, _)| n + 1)
        .collect()
}

/// `str.isidentifier`.
fn is_identifier(text: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(text) else {
        return false;
    };
    let mut chars = text.chars();
    chars.next().is_some_and(identifier_start) && chars.all(identifier_continue)
}

/// Python 3.13's XID_Start, with the underscore, as `str.isidentifier` takes a first char.
fn identifier_start(c: char) -> bool {
    (c == '_' || unicode_ident::is_xid_start(c)) && known_to_python(c)
}

/// Python 3.13's XID_Continue.
pub(super) fn identifier_continue(c: char) -> bool {
    unicode_ident::is_xid_continue(c) && known_to_python(c)
}

/// False for the characters a newer Unicode added to the identifier classes.
pub(super) fn known_to_python(c: char) -> bool {
    tables::NEWER_IDENTIFIER_CHARS
        .binary_search_by(|&(low, high)| {
            if high < c {
                std::cmp::Ordering::Less
            } else if low > c {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_err()
}

/// `pipeline.repo_module_names`: the top-level names a Python file of the repository can
/// import another one by. Standard-library names are left out unless the tree defines
/// that module itself at such a place.
pub(super) fn repo_module_names(entries: &[&[u8]]) -> HashSet<String> {
    let paths: Vec<&[u8]> = entries
        .iter()
        .copied()
        .filter(|p| p.ends_with(b".py") || p.ends_with(b".pyi"))
        .collect();
    let packages: HashSet<&[u8]> = paths
        .iter()
        .filter_map(|p| {
            let slash = p.iter().rposition(|&b| b == b'/')?;
            matches!(&p[slash + 1..], b"__init__.py" | b"__init__.pyi").then(|| &p[..slash])
        })
        .collect();
    let mut out: HashSet<String> = HashSet::new();
    let mut defined: HashSet<String> = HashSet::new();
    for path in paths {
        let parts: Vec<&[u8]> = path.split(|&b| b == b'/').collect();
        let last = parts[parts.len() - 1];
        let stem = last
            .iter()
            .rposition(|&b| b == b'.')
            .map_or(last, |dot| &last[..dot]);
        let names: Vec<&[u8]> = parts[..parts.len() - 1]
            .iter()
            .copied()
            .chain(std::iter::once(stem))
            .collect();
        // The length of `"/".join(parts[:j])`.
        let prefix = |j: usize| -> &[u8] {
            let len = parts[..j].iter().map(|p| p.len()).sum::<usize>() + j.saturating_sub(1);
            &path[..len]
        };
        for (i, seg) in names.iter().enumerate() {
            if (1..=i).any(|j| packages.contains(prefix(j))) {
                break;
            }
            if !is_identifier(seg) {
                continue;
            }
            let seg = String::from_utf8_lossy(seg).into_owned();
            if i == names.len() - 1 || packages.contains(prefix(i + 1)) {
                defined.insert(seg.clone());
            }
            out.insert(seg);
        }
    }
    out.retain(|n| {
        n != "__init__" && (!tables::STDLIB_MODULES.contains(&n.as_str()) || defined.contains(n))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_other_encodings_to_the_whole_module_checks() {
        for (text, want) in [
            ("\"\"\"Decoding helpers.\"\"\"\nx = 1\n", true),
            ("import encodings\n# coding: latin-1\n", true),
            ("x = 1  # transcoding: done\n", true),
            ("# -*- coding: utf-8 -*-\nx = 1\n", true),
            (
                "#!/usr/bin/env python\n# vim: set fileencoding=UTF_8 :\n",
                true,
            ),
            ("# coding=utf-8-sig\n", true),
            ("\n# -*- coding: latin-1 -*-\n", false),
            ("# coding: cp1252\n", false),
            ("# a\r# coding: latin-1\n", false),
            ("# a\n# b\n# coding: latin-1\n", true),
            ("# coding: no-such-codec\n", true),
        ] {
            assert_eq!(reads_as_utf8(text.as_bytes()), want, "{text:?}");
        }
    }

    #[test]
    fn finds_added_lines_as_python_splits_them() {
        let text = "a = 1\rb = 2  \r\nc = 3\n";
        let added = vec!["b = 2".to_owned(), "c = 3\rd".to_owned()];
        let got = added_line_numbers(text, &added);
        assert_eq!(got, HashSet::from([2, 3]));
    }

    #[test]
    fn takes_identifier_characters_from_unicode_15_1_as_python_3_13_does() {
        // Counts from CPython 3.13.18: chr(c).isidentifier() and ("a" + chr(c)).isidentifier().
        let chars = || (0..0x11_0000).filter_map(char::from_u32);
        assert_eq!(chars().filter(|&c| identifier_start(c)).count(), 136_945);
        assert_eq!(chars().filter(|&c| identifier_continue(c)).count(), 140_089);
        assert!(is_identifier("caf\u{e9}_1".as_bytes()));
        assert!(!is_identifier("\u{558}".as_bytes()));
        assert!(!is_identifier("a\u{1acf}".as_bytes()));
    }

    #[test]
    fn names_repository_modules_as_the_pipeline_does() {
        let paths: Vec<&[u8]> = vec![
            b"app/__init__.py",
            b"app/llm/openai.py",
            b"src/calc.py",
            b"tests/test_x.py",
            b"json.py",
            b"lib/os/__init__.py",
            b"tools/1bad.py",
            b"__init__.py",
            b"README.md",
        ];
        let mut got: Vec<String> = repo_module_names(&paths).into_iter().collect();
        got.sort();
        assert_eq!(
            got,
            [
                "app", "calc", "json", "lib", "os", "src", "test_x", "tests", "tools"
            ]
        );
    }
}
