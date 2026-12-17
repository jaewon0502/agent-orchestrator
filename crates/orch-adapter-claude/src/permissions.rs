//! File tool permissions and preemptive R1 write denials (DN-33).
//! The engine still checks the collected diff after a worker finishes.

use std::path::{Path, PathBuf};

use orch_harness::{LaunchError, Role, paths};
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

/// Entries of the manager's state root that hold its database, canonical
/// repositories, pinned CLIs, other login homes, sockets and logs. Keeping
/// them, and other attempts' worktrees, from a turn's file tools keeps judging
/// blind and worker and judge memory apart (quality isolation, not a sandbox).
const STATE_ENTRIES: &[&str] = &[
    "orch.db",
    "orch.db-wal",
    "orch.db-shm",
    "orch.db-journal",
    "repos",
    "cli",
    "agy-homes",
    "codex-homes",
    "sockets",
    "logs",
];
/// The characters of an attempt id (`gitops::check_attempt_id`), `-` last
/// so that it stays a literal inside a character class.
const ID_CHARS: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz_-";

fn unusable() -> LaunchError {
    LaunchError("invalid Claude read denial".into())
}

fn glob_pattern(glob: &str) -> Result<String, LaunchError> {
    let invalid = || LaunchError("invalid Claude write denial".into());
    if glob.starts_with(['/', '~']) || glob.bytes().any(|b| b.is_ascii_control()) {
        return Err(invalid());
    }
    let mut segments = Vec::new();
    for segment in glob.split_terminator('/') {
        match segment {
            "" | "." | ".." => return Err(invalid()),
            "**" if segments.last() == Some(&"**") => continue,
            _ => segments.push(segment),
        }
    }
    if segments.is_empty() {
        return Err(invalid());
    }
    if glob.ends_with('/') && segments.last() != Some(&"**") {
        segments.push("**");
    }
    // The CLI reads gitignore character classes and groups. Broaden denials
    // by one character for each literal with an ambiguous interpretation.
    let pattern = segments
        .join("/")
        .replace(['[', ']', '\\', '(', ')', '{', '}'], "?");
    let kept = pattern.trim_end_matches(' ');
    Ok(format!("{kept}{}", "?".repeat(pattern.len() - kept.len())))
}

fn spellings(dir: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![dir.to_owned()];
    let resolved = paths::realpath(dir);
    if resolved != dir {
        dirs.push(resolved);
    }
    dirs
}

// Rule paths have no documented escape, so a character the matcher may read
// as syntax becomes `?`. That still matches it and only widens a deny.
fn prefixes(dirs: &[PathBuf]) -> Result<Vec<String>, LaunchError> {
    let mut prefixes = Vec::new();
    for dir in dirs {
        let text = dir.to_str().ok_or_else(unusable)?;
        for spelling in [text.to_owned(), text.nfc().collect(), text.nfd().collect()] {
            let prefix = spelling.replace(['[', ']', '\\', '(', ')', '{', '}', '*', '?'], "?");
            if !prefixes.contains(&prefix) {
                prefixes.push(prefix);
            }
        }
    }
    Ok(prefixes)
}

fn denied_edits(dirs: &[PathBuf], globs: &[String]) -> Result<Vec<String>, LaunchError> {
    let patterns = globs
        .iter()
        .map(|s| glob_pattern(s))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(prefixes(dirs)?
        .into_iter()
        .flat_map(|prefix| {
            patterns
                .iter()
                .map(move |pattern| format!("Edit(/{prefix}/{pattern})"))
        })
        .collect())
}

/// Read denials for `dir` itself (`""`) or for `names` below it, in every spelling.
fn denied_reads(deny: &mut Vec<String>, dir: &Path, names: &[String]) -> Result<(), LaunchError> {
    for prefix in prefixes(&spellings(dir))? {
        for name in names {
            let path = if name.is_empty() {
                prefix.clone()
            } else {
                format!("{prefix}/{name}")
            };
            for rule in [format!("Read(/{path})"), format!("Read(/{path}/**)")] {
                if !deny.contains(&rule) {
                    deny.push(rule);
                }
            }
        }
    }
    Ok(())
}

/// The path of `child` inside `dir`, written or resolved, compared in NFC.
fn inside(dir: &Path, child: &Path) -> Option<PathBuf> {
    let nfc = |p: &Path| {
        p.to_str()
            .map(|s| PathBuf::from(s.nfc().collect::<String>()))
    };
    [
        (dir.to_owned(), child.to_owned()),
        (paths::realpath(dir), paths::realpath(child)),
    ]
    .into_iter()
    .find_map(|(dir, child)| Some(nfc(&child)?.strip_prefix(nfc(&dir)?).ok()?.to_owned()))
}

// Every name an attempt id can take except `own`, without negated character
// classes, whose syntax gitignore-style matchers do not share: a name that
// differs at some position, a shorter prefix of `own`, or a longer name.
// A class leaves out both cases of the own character, so a matcher that
// folds case still leaves the own worktree readable. Ids are `A<digits>`,
// so no attempt differs from another only in case.
fn siblings(own: &str) -> Option<Vec<String>> {
    if own.is_empty() || !own.chars().all(|c| ID_CHARS.contains(c)) {
        return None;
    }
    let mut names = Vec::new();
    for (i, c) in own.char_indices() {
        let head = &own[..i];
        if i > 0 {
            names.push(head.to_owned());
        }
        let class: String = ID_CHARS
            .chars()
            .filter(|d| !d.eq_ignore_ascii_case(&c))
            .collect();
        names.push(format!("{head}[{class}]*"));
    }
    names.push(format!("{own}?*"));
    Some(names)
}

// Deny rules beat allow rules, so a state root that holds the workdir (the
// default <root>/worktrees/<attempt> layout) cannot be denied whole. Deny its
// manager data and every other attempt's worktree instead. Refuse a layout
// the rules cannot express rather than leave those readable.
fn denied_state(deny: &mut Vec<String>, root: &Path, workdir: &Path) -> Result<(), LaunchError> {
    let Some(rest) = inside(root, workdir) else {
        return denied_reads(deny, root, &[String::new()]);
    };
    let mut parts = rest.iter().map(|p| p.to_str());
    let first = parts.next().flatten().ok_or_else(unusable)?;
    if STATE_ENTRIES.contains(&first) {
        return Err(unusable());
    }
    let mut names: Vec<String> = STATE_ENTRIES.iter().map(|&s| s.to_owned()).collect();
    if first == "worktrees" {
        let own = parts.next().flatten().ok_or_else(unusable)?;
        let others = siblings(own).ok_or_else(unusable)?;
        names.extend(others.into_iter().map(|s| format!("worktrees/{s}")));
    } else {
        names.push("worktrees".into());
    }
    denied_reads(deny, root, &names)
}

/// `control` and `roots`: the manager's control directories and state roots,
/// the engine's own and those at their default places in the login home.
pub(super) fn settings(
    role: Role,
    workdir: &Path,
    state: &Path,
    login: &Path,
    control: &[PathBuf],
    roots: &[PathBuf],
    globs: &[String],
) -> Result<Value, LaunchError> {
    let mut deny = vec![
        "Read(**/.git)".to_owned(),
        "Read(**/.git/**)".to_owned(),
        "Edit(**/.git)".to_owned(),
        "Edit(**/.git/**)".to_owned(),
    ];
    let resolved = paths::realpath(workdir);
    for path in paths::home_secret_paths(login, &[], &[state.to_owned()]) {
        if !workdir.starts_with(&path) && !resolved.starts_with(&path) {
            denied_reads(&mut deny, &path, &[String::new()])?;
        }
    }
    for dir in control {
        if inside(dir, workdir).is_some() {
            return Err(unusable());
        }
        denied_reads(&mut deny, dir, &[String::new()])?;
    }
    for root in roots {
        denied_state(&mut deny, root, workdir)?;
    }
    let mut permissions = json!({
        "defaultMode":"default",
        "disableBypassPermissionsMode":"disable",
    });
    if role == Role::R1 {
        let dirs = spellings(workdir);
        let mut allow = vec!["Bash".to_owned()];
        allow.extend(dirs.iter().map(|d| format!("Edit(/{}/**)", d.display())));
        permissions["allow"] = json!(allow);
        permissions["blockWritesOutsideWorkingDirectories"] = json!(true);
        deny.extend(denied_edits(&dirs, globs)?);
    }
    permissions["deny"] = json!(deny);
    Ok(json!({"disableClaudeAiConnectors":true, "permissions":permissions}))
}
