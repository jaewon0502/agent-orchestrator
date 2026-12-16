//! DN-15. A collector snapshot may predate the attempt's final file scan.

use std::sync::LazyLock;

use orch_store::read::AttemptRow;
use regex::Regex;

use crate::gitops::{Canonical, CanonicalError, DEFAULT_TEXT_LIMIT, Run, WIP_PREFIX};
use crate::pystr::{py_lines, py_strip};
use crate::redact;

/// Only resume changed work that we could read and check against its original start tree.
pub(super) fn restart_seed(git: &Canonical, attempt: &AttemptRow) -> Option<String> {
    let start = &attempt.start_tree;
    let head = git
        .ref_value(&format!("{WIP_PREFIX}{}", attempt.id))
        .ok()??;
    let tree = git.tree_of(&head).ok()?;
    if start.is_empty()
        || tree == git.tree_of(start).ok()?
        || !safe_snapshot(git, start, &tree).ok()?
    {
        return None;
    }
    Some(tree)
}

// handoff.strip_controls keeps line breaks and expands tabs before the pattern scan.
static CONTROLS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{C}&&[^\n]]").expect("control characters"));
static BREAKS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\r\n?|\n|\\r(?:\\n)?|\\n").expect("real or escaped line breaks"));

fn safe_snapshot(git: &Canonical, start: &str, tree: &str) -> Result<bool, CanonicalError> {
    safe_output(git, start, tree, "")
}

fn collect_findings(text: &str, pieces: &mut Vec<String>) -> bool {
    let text = text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\t', "    ");
    let clean = CONTROLS.replace_all(&text, "");
    for hit in redact::find(&clean) {
        let before = pieces.len();
        pieces.extend(
            BREAKS
                .split(&clean[hit.start..hit.end])
                .map(py_strip)
                .filter(|line| !line.is_empty())
                .map(str::to_owned),
        );
        if hit.registered || pieces.len() == before {
            return false;
        }
    }
    true
}

/// Scan the final response and changed files together so that both use
/// the same start-tree exception for examples already checked in.
pub(super) fn safe_output(
    git: &Canonical,
    start: &str,
    tree: &str,
    message: &str,
) -> Result<bool, CanonicalError> {
    let mut pieces = Vec::new();
    if !collect_findings(message, &mut pieces) {
        return Ok(false);
    }
    for change in git.changes::<&str>(start, tree, &[])? {
        let Some(oid) = change.new_blob else { continue };
        if change.is_symlink || change.status == "D" {
            continue;
        }
        let blob = git.blob_text(&oid, DEFAULT_TEXT_LIMIT)?;
        if !blob.binary && !collect_findings(&blob.text, &mut pieces) {
            return Ok(false);
        }
    }
    if pieces.is_empty() {
        return Ok(true);
    }
    // attempt._new_leaks: each line of each match must already occur somewhere
    // in the start tree. Keep matched text off the command line and out of errors.
    pieces.sort_unstable();
    pieces.dedup();
    let result = git.run(
        &[
            "grep",
            "-I",
            "-h",
            "-o",
            "-F",
            "--no-line-number",
            "--no-column",
            "-f",
            "-",
            start,
        ],
        Run {
            input: Some(pieces.join("\n").as_bytes()),
            ok: &[0, 1],
            ..Run::default()
        },
    )?;
    let output = String::from_utf8_lossy(&result.stdout);
    let lines = py_lines(&output);
    Ok(pieces
        .iter()
        .all(|p| lines.iter().any(|line| line.contains(p))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitops::{CollectOpts, Git, GitOptions};
    use std::fs;

    #[test]
    fn every_line_of_a_multiline_finding_must_be_known() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let git = Git::new(&tmp.path().join("config"), GitOptions::default())?;
        let repo = tmp.path().join("repo.git");
        git.run(
            &["init", "--bare", "-q", repo.to_str().unwrap()],
            &Run::default(),
        )?;
        let git = Canonical::new(git, &repo);
        let files = tmp.path().join("files");
        fs::create_dir(&files)?;

        // Synthetic delimiters around ordinary words, copied to another file
        // with JSON line breaks and a zero-width character in the header.
        let marker = "PRIVATE KEY";
        let example = format!("-----BEGIN {marker}-----\r\nexample only\r\n-----END {marker}-----");
        fs::write(files.join("docs"), &example)?;
        let start = git.collect_tree(&files, &CollectOpts::default())?;
        let copy = example
            .replace("\r\n", r"\r\n")
            .replace("BEGIN", "BE\u{200b}GIN");
        fs::write(files.join("copy"), &copy)?;
        let known = git.collect_tree(&files, &CollectOpts::default())?;
        assert!(safe_snapshot(&git, &start, &known)?);
        assert!(safe_output(&git, &start, &known, &copy)?);
        assert!(!safe_output(
            &git,
            &start,
            &known,
            &copy.replace("example only", "changed example")
        )?);
        fs::write(
            files.join("copy"),
            copy.replace("example only", "changed example"),
        )?;
        let new = git.collect_tree(&files, &CollectOpts::default())?;
        assert!(!safe_snapshot(&git, &start, &new)?);
        Ok(())
    }
}
