//! Whole-module Python checks for the non-executing stage (PORTING.md §6.1 (나)).
//! The ast part of the reference's `static.scan` runs once per check in the operator's
//! interpreter (`python_checks.py`); only findings on added lines count, and a line rule
//! that already reported the same finding is not repeated, as in the reference.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;
use serde_json::json;

use super::added::MAX_SCAN_CHARS;
use super::line_checks;
use super::local::Local;
use super::pytest_collect::PytestCollect;
use crate::gitops::{Canonical, CanonicalError, EXEC_MODE, FILE_MODE};
use crate::pystr::py_lines;
use crate::{protected, testfiles};

/// Most bytes of the tree's other Python files written for the repository module
/// index. A file past it reads as unreadable, which the reference counts (strict).
const INDEX_BYTES: u64 = 16 * MAX_SCAN_CHARS as u64;

/// A changed Python file after the line scan, as `pipeline.nonexec_stage` hands it to
/// `static.scan`.
#[derive(Debug, PartialEq, Eq)]
pub struct PythonFile {
    pub(super) path: String,
    pub(super) oid: String,
    /// The added lines (none for a mode-only change), or the whole file's lines when the
    /// diff showed no hunk (`diff` false).
    pub(super) lines: Vec<String>,
    pub(super) diff: bool,
    /// New-side numbers of `lines`, when every one has one.
    pub(super) numbers: Option<Vec<usize>>,
    /// False when a coding cookie left the line rules to this step.
    pub(super) scanned: bool,
}

#[derive(Deserialize)]
struct Found {
    /// None: an import hijack, which gets no ast pass.
    parsed: Option<bool>,
    keys: Vec<String>,
    /// The text as Python decodes it, for an encoding other than UTF-8.
    decoded: Option<String>,
}

/// The failure codes the whole-module checks add for `files`, or None when the
/// interpreter gave no usable answer (the inspection stays incomplete).
///
/// # Errors
/// Git failures, which do not count against the worker.
pub(super) fn inspect(
    local: &Local,
    git: &Canonical,
    tree: &str,
    files: &[PythonFile],
    acceptance: &[String],
    ids: &[String],
    collect: &PytestCollect,
) -> Result<Option<Vec<&'static str>>, CanonicalError> {
    let product: Vec<bool> = files
        .iter()
        .map(|f| {
            !testfiles::is_test_file(&f.path, &collect.test_roots)
                && !protected::is_import_hijack::<_, &str>(&f.path, true, &collect.plugins, None)
                && !protected::matches_any(&f.path, acceptance, true)
        })
        .collect();
    let entries = git.ls_tree(tree)?;
    let manifest_files: Vec<_> = files
        .iter()
        .zip(&product)
        .enumerate()
        .map(|(i, (f, &product))| {
            json!({
                "path": f.path,
                "file": i,
                "product": product,
                "hijack": protected::is_import_hijack::<_, &str>(&f.path, true, &collect.plugins, None),
                "imports_product": protected::matches_any(&f.path, &collect.imports_product, false),
                "diff": f.diff.then(|| json!({"lines": f.lines, "numbers": f.numbers})),
            })
        })
        .collect();
    // pipeline._repo_source is there only when the test config imports product files.
    let index = !collect.imports_product.is_empty()
        && manifest_files
            .iter()
            .any(|f| f["product"] == true && f["imports_product"] == true);
    let manifest = json!({"index": index, "files": manifest_files});
    let raw: u64 = files.len() as u64 * MAX_SCAN_CHARS as u64;
    // Each decoded character is at most twelve bytes of ASCII JSON.
    let limit = usize::try_from(12 * raw + (1 << 16)).unwrap_or(usize::MAX);
    let output = local.python_checks(limit, |work| -> Result<(), CanonicalError> {
        let mut paths = Vec::new();
        let mut repo = Vec::new();
        for (i, (path, entry)) in entries.iter().enumerate() {
            paths.extend_from_slice(path.as_bytes());
            paths.push(0);
            if index
                && matches!(entry.mode.as_str(), FILE_MODE | EXEC_MODE)
                && path.as_bytes().ends_with(b".py")
            {
                repo.push((i, entry.oid.as_str()));
            }
        }
        fs::write(work.join("paths"), paths)?;
        fs::write(work.join("manifest.json"), manifest.to_string())?;
        write_blobs(
            git,
            &work.join("files"),
            files.iter().map(|f| f.oid.as_str()).enumerate(),
            u64::MAX,
        )?;
        if index {
            write_blobs(git, &work.join("repo"), repo.into_iter(), INDEX_BYTES)?;
        }
        Ok(())
    })?;
    let Ok(output) = output else { return Ok(None) };
    let Ok(found) = serde_json::from_slice::<Vec<Found>>(&output) else {
        return Ok(None);
    };
    if found.len() != files.len() {
        return Ok(None);
    }
    let mut out = Vec::new();
    for ((file, found), product) in files.iter().zip(found).zip(product) {
        let decoded;
        let lines = match &found.decoded {
            // The line scan read this file's UTF-8 lines although Python reads another
            // encoding: no complete answer.
            Some(_) if file.scanned => return Ok(None),
            Some(text) => {
                decoded = py_lines(text)
                    .into_iter()
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                &decoded
            }
            None => &file.lines,
        };
        if !file.scanned {
            let numbers = found
                .decoded
                .is_none()
                .then_some(file.numbers.as_deref())
                .flatten();
            out.extend(line_checks::scan(
                &file.path,
                lines,
                numbers,
                acceptance,
                ids,
                &collect.test_roots,
                &collect.plugins,
            ));
        }
        match found.parsed {
            None => {}
            Some(false) if product => out.push("python_unparsable"),
            // A test file that does not parse gets the runner's line rules instead.
            Some(false) => out.extend(
                line_checks::python_keys(lines, true)
                    .into_iter()
                    .map(|_| "tripwire"),
            ),
            Some(true) => {
                let seen: BTreeSet<&str> = if product {
                    line_checks::python_keys(lines, false).into_iter().collect()
                } else {
                    BTreeSet::new()
                };
                out.extend(
                    found
                        .keys
                        .iter()
                        .filter(|key| !seen.contains(key.as_str()))
                        .map(|_| "tripwire"),
                );
            }
        }
    }
    Ok(Some(out))
}

/// Write each blob's raw bytes to `dir/<index>`, up to `budget` bytes in all; a blob past
/// the budget is left out.
fn write_blobs<'a>(
    git: &Canonical,
    dir: &Path,
    blobs: impl Iterator<Item = (usize, &'a str)>,
    budget: u64,
) -> Result<(), CanonicalError> {
    fs::create_dir(dir)?;
    let (names, oids): (Vec<usize>, Vec<&str>) = blobs.unzip();
    let mut left = budget;
    git.blob_bytes(&oids, MAX_SCAN_CHARS as u64, |i, data| {
        let Some(data) = data else { return Ok(()) };
        if data.len() as u64 > left {
            left = 0;
            return Ok(());
        }
        left -= data.len() as u64;
        fs::write(dir.join(names[i].to_string()), data)
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Cookie {
    None,
    Utf8,
    /// Another encoding, or one this reader cannot tell apart from it.
    Other,
}

/// The PEP 263 coding declaration, found as `tokenize.detect_encoding` finds it:
/// on the first line, or on the second after a blank or comment first line.
pub(super) fn cookie(text: &str) -> Cookie {
    static COOKIE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\A[ \t\x0c]*#.*?coding[:=][ \t]*([-A-Za-z0-9_.]+)").expect("static pattern")
    });
    static BLANK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\A[ \t\x0c]*(?:[#\r\n]|\z)").expect("static pattern"));
    let mut lines = text.split_inclusive('\n');
    for (index, line) in lines.by_ref().take(2).enumerate() {
        if line.contains('\r') && line.contains("coding") {
            // A lone CR ends a line for some readers and not for others.
            return Cookie::Other;
        }
        if let Some(found) = COOKIE.captures(line) {
            let name = found[1].to_ascii_lowercase().replace('_', "-");
            return if name == "utf-8" || name.starts_with("utf-8-") {
                Cookie::Utf8
            } else {
                Cookie::Other
            };
        }
        if index == 0 && !BLANK.is_match(line) {
            break;
        }
    }
    Cookie::None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_coding_declarations_as_python_does() {
        for (text, want) in [
            ("\"\"\"Decoding helpers.\"\"\"\nx = 1\n", Cookie::None),
            ("import encodings\n# coding: latin-1\n", Cookie::None),
            ("x = 1  # transcoding: done\n", Cookie::None),
            ("# -*- coding: utf-8 -*-\nx = 1\n", Cookie::Utf8),
            (
                "#!/usr/bin/env python\n# vim: set fileencoding=UTF_8 :\n",
                Cookie::Utf8,
            ),
            ("# coding=utf-8-sig\n", Cookie::Utf8),
            ("\n# -*- coding: latin-1 -*-\n", Cookie::Other),
            ("# coding: cp1252\n", Cookie::Other),
            ("# a\r# coding: latin-1\n", Cookie::Other),
            ("# a\n# b\n# coding: latin-1\n", Cookie::None),
        ] {
            assert_eq!(cookie(text), want, "{text:?}");
        }
    }
}
