//! File tool permissions and preemptive R1 write denials (DN-33).
//! The engine still checks the collected diff after a worker finishes.

use std::path::{Path, PathBuf};

use orch_harness::{LaunchError, Role, paths};
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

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

fn spellings(workdir: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![workdir.to_owned()];
    let resolved = paths::realpath(workdir);
    if resolved != workdir {
        dirs.push(resolved);
    }
    dirs
}

fn denied_edits(dirs: &[PathBuf], globs: &[String]) -> Result<Vec<String>, LaunchError> {
    let patterns = globs
        .iter()
        .map(|s| glob_pattern(s))
        .collect::<Result<Vec<_>, _>>()?;
    let mut prefixes = Vec::new();
    for dir in dirs {
        let text = dir
            .to_str()
            .ok_or_else(|| LaunchError("invalid worktree path".into()))?;
        for spelling in [text.to_owned(), text.nfc().collect(), text.nfd().collect()] {
            let prefix = spelling.replace(['[', ']', '\\', '(', ')', '{', '}', '*', '?'], "?");
            if !prefixes.contains(&prefix) {
                prefixes.push(prefix);
            }
        }
    }
    Ok(prefixes
        .into_iter()
        .flat_map(|prefix| {
            patterns
                .iter()
                .map(move |pattern| format!("Edit(/{prefix}/{pattern})"))
        })
        .collect())
}

pub(super) fn settings(
    role: Role,
    workdir: &Path,
    state: &Path,
    login: &Path,
    globs: &[String],
) -> Result<Value, LaunchError> {
    let mut deny = vec![
        "Read(**/.git)".to_owned(),
        "Read(**/.git/**)".to_owned(),
        "Edit(**/.git)".to_owned(),
        "Edit(**/.git/**)".to_owned(),
    ];
    let resolved = paths::realpath(workdir);
    let protected = [
        state.to_owned(),
        login.join(".config/agent-orchestrator"),
        login.join(".local/state/agent-orchestrator"),
    ];
    for path in paths::home_secret_paths(login, &[], &protected) {
        if !workdir.starts_with(&path) && !resolved.starts_with(&path) {
            deny.push(format!("Read(/{})", path.display()));
            deny.push(format!("Read(/{}/**)", path.display()));
        }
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
