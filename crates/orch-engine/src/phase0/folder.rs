//! Folder classification for Screen 0 and `orch "<sentence>"` (`ux_query("folder", {path})`,
//! DESIGN.md §25.1, §27.5, §27.7).
//!
//! The resident manager's working directory differs from the caller's, so relative paths are
//! always classified as [`FolderKind::Refused`]. Any path inside or an ancestor of the orch
//! state root or configuration root (including `/` and `$HOME`), a non-directory, an unreadable
//! directory, or a directory owned by another user is also [`FolderKind::Refused`].

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use orch_contract::{FolderInfo, FolderKind};

/// Maximum entries read per directory when scanning for manifests and languages.
const MAX_SCAN_ENTRIES: usize = 256;

/// Roots the engine uses to refuse self-overlapping directories and format `path_display`.
#[derive(Clone, Debug, Default)]
pub struct FolderGuard {
    /// Forbidden roots whose descendants and ancestors are refused (orch state & config roots).
    pub forbidden_roots: Vec<PathBuf>,
    /// User home directory used to abbreviate `path_display` as `~/...` when under home.
    pub home: Option<PathBuf>,
}

impl FolderGuard {
    /// Guard with the standard orch state root, config root, and optional user home.
    #[must_use]
    pub fn new(state_root: PathBuf, config_root: PathBuf, home: Option<PathBuf>) -> Self {
        Self {
            forbidden_roots: vec![state_root, config_root],
            home,
        }
    }

    fn is_forbidden(&self, canon: &Path) -> bool {
        if canon.parent().is_none() {
            return true;
        }
        if let Some(home) = &self.home
            && let Ok(canon_home) = canonical_or_existing(home)
            && canon == canon_home
        {
            return true;
        }
        for root in &self.forbidden_roots {
            if let Ok(canon_root) = canonical_or_existing(root)
                && (canon.starts_with(&canon_root) || canon_root.starts_with(canon))
            {
                return true;
            }
        }
        false
    }

    fn display(&self, path: &Path) -> String {
        if let Some(home) = &self.home
            && let Ok(canon_home) = canonical_or_existing(home)
            && let Ok(rel) = path.strip_prefix(&canon_home)
        {
            let rel_s = sanitize_display(&rel.to_string_lossy());
            return if rel_s.is_empty() {
                "~".to_owned()
            } else {
                format!("~/{rel_s}")
            };
        }
        sanitize_display(&path.to_string_lossy())
    }
}

/// Canonicalize `path` if it exists; otherwise canonicalize the deepest existing ancestor and
/// rejoin the remaining components so absent roots (like an uncreated config dir) still match.
fn canonical_or_existing(path: &Path) -> std::io::Result<PathBuf> {
    if let Ok(c) = path.canonicalize() {
        return Ok(c);
    }
    let mut tail = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(c) = cur.canonicalize() {
            let mut out = c;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return Ok(out);
        }
        let Some(name) = cur.file_name() else {
            return Ok(path.to_path_buf());
        };
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return Ok(path.to_path_buf());
        };
        cur = parent;
    }
}

/// Strip ASCII/Unicode control characters so untrusted path bytes never enter display strings.
fn sanitize_display(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

fn refused(path_display: String) -> FolderInfo {
    FolderInfo {
        path_display,
        kind: FolderKind::Refused,
        default_branch: None,
        dirty_files: None,
        manifests: Vec::new(),
        languages: Vec::new(),
    }
}

/// Inspect `raw_path` and classify it for Phase 0 (`ux_query("folder", {path})`).
///
/// Relative paths, paths containing NUL bytes, non-directories, directories owned by another
/// user, and paths inside or enclosing any forbidden root in `guard` return
/// [`FolderKind::Refused`].
#[must_use]
pub fn inspect(raw_path: &str, guard: &FolderGuard) -> FolderInfo {
    if raw_path.trim().is_empty() || raw_path.contains('\0') {
        return refused(sanitize_display(raw_path));
    }
    let path = Path::new(raw_path);
    if !path.is_absolute() {
        return refused(sanitize_display(raw_path));
    }
    let Ok(canon) = path.canonicalize() else {
        return refused(sanitize_display(raw_path));
    };
    let display = guard.display(&canon);
    let Ok(meta) = fs::metadata(&canon) else {
        return refused(display);
    };
    if !meta.is_dir() || !owned_by_current_user(&meta) || guard.is_forbidden(&canon) {
        return refused(display);
    }

    if let Some(toplevel) = git_toplevel(&canon) {
        let Ok(canon_top) = toplevel.canonicalize() else {
            return refused(display);
        };
        let Ok(top_meta) = fs::metadata(&canon_top) else {
            return refused(display);
        };
        if !owned_by_current_user(&top_meta) || guard.is_forbidden(&canon_top) {
            return refused(display);
        }
        let default_branch = git_default_branch(&canon);
        let dirty_files = git_dirty_files(&canon);
        let (manifests, languages) = scan_project(&canon);
        return FolderInfo {
            path_display: display,
            kind: FolderKind::Git,
            default_branch,
            dirty_files,
            manifests,
            languages,
        };
    }

    let Ok(mut entries) = fs::read_dir(&canon) else {
        return refused(display);
    };
    let has_any = entries.next().is_some();
    if !has_any {
        return FolderInfo {
            path_display: display,
            kind: FolderKind::Empty,
            default_branch: None,
            dirty_files: None,
            manifests: Vec::new(),
            languages: Vec::new(),
        };
    }

    let (manifests, languages) = scan_project(&canon);
    FolderInfo {
        path_display: display,
        kind: FolderKind::Plain,
        default_branch: None,
        dirty_files: None,
        manifests,
        languages,
    }
}

fn owned_by_current_user(meta: &fs::Metadata) -> bool {
    // SAFETY: geteuid is always safe and has no preconditions.
    let euid = unsafe { libc::geteuid() };
    meta.uid() == euid
}

fn git_cmd(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

fn git_toplevel(dir: &Path) -> Option<PathBuf> {
    let inside = git_cmd(dir, &["rev-parse", "--is-inside-work-tree"])?;
    if String::from_utf8_lossy(&inside).trim() != "true" {
        return None;
    }
    let out = git_cmd(dir, &["rev-parse", "--show-toplevel"])?;
    let trimmed = String::from_utf8(out)
        .ok()?
        .trim_end_matches(['\r', '\n'])
        .to_owned();
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

fn git_default_branch(dir: &Path) -> Option<String> {
    if let Some(out) = git_cmd(
        dir,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    ) {
        let s = String::from_utf8_lossy(&out).trim().to_owned();
        if let Some(branch) = s.strip_prefix("origin/")
            && !branch.is_empty()
        {
            return Some(branch.to_owned());
        }
    }
    if let Some(out) = git_cmd(dir, &["symbolic-ref", "--quiet", "--short", "HEAD"]) {
        let s = String::from_utf8_lossy(&out).trim().to_owned();
        if !s.is_empty() {
            return Some(s);
        }
    }
    for candidate in ["main", "master"] {
        let full = format!("refs/heads/{candidate}");
        if git_cmd(dir, &["show-ref", "--verify", "--quiet", &full]).is_some() {
            return Some(candidate.to_owned());
        }
    }
    None
}

fn git_dirty_files(dir: &Path) -> Option<i64> {
    let out = git_cmd(
        dir,
        &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
    )?;
    let mut count: i64 = 0;
    let mut iter = out.split(|&b| b == 0);
    while let Some(entry) = iter.next() {
        if entry.is_empty() {
            continue;
        }
        count += 1;
        // Rename/copy porcelain v1 -z entries emit a second NUL-terminated original path.
        if entry.len() >= 2 && matches!(entry[0], b'R' | b'C') {
            let _ = iter.next();
        }
    }
    Some(count)
}

fn scan_project(dir: &Path) -> (Vec<String>, Vec<String>) {
    let mut manifests = BTreeSet::new();
    let mut languages = BTreeSet::new();
    let mut has_tsconfig = false;
    let mut has_package_json = false;

    if let Ok(rd) = fs::read_dir(dir) {
        for entry in rd.take(MAX_SCAN_ENTRIES).flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            match name.as_str() {
                "Cargo.toml" => {
                    manifests.insert(name);
                    languages.insert("rust".to_owned());
                }
                "pyproject.toml" | "setup.py" | "setup.cfg" | "requirements.txt" | "Pipfile"
                | "uv.lock" => {
                    manifests.insert(name);
                    languages.insert("python".to_owned());
                }
                "package.json" => {
                    manifests.insert(name);
                    has_package_json = true;
                }
                "tsconfig.json" => {
                    manifests.insert(name);
                    has_tsconfig = true;
                    languages.insert("typescript".to_owned());
                }
                "go.mod" => {
                    manifests.insert(name);
                    languages.insert("go".to_owned());
                }
                "pom.xml" | "build.gradle" => {
                    manifests.insert(name);
                    languages.insert("java".to_owned());
                }
                "build.gradle.kts" => {
                    manifests.insert(name);
                    languages.insert("kotlin".to_owned());
                }
                "Gemfile" => {
                    manifests.insert(name);
                    languages.insert("ruby".to_owned());
                }
                "composer.json" => {
                    manifests.insert(name);
                    languages.insert("php".to_owned());
                }
                "mix.exs" => {
                    manifests.insert(name);
                    languages.insert("elixir".to_owned());
                }
                "Package.swift" => {
                    manifests.insert(name);
                    languages.insert("swift".to_owned());
                }
                "pubspec.yaml" => {
                    manifests.insert(name);
                    languages.insert("dart".to_owned());
                }
                "CMakeLists.txt" | "Makefile" => {
                    manifests.insert(name);
                }
                _ => {}
            }
        }
    }

    if has_package_json && !has_tsconfig {
        languages.insert("javascript".to_owned());
    }

    if languages.is_empty() {
        scan_extensions(dir, &mut languages);
        let src = dir.join("src");
        if src.is_dir() {
            scan_extensions(&src, &mut languages);
        }
    }

    (
        manifests.into_iter().collect(),
        languages.into_iter().collect(),
    )
}

fn scan_extensions(dir: &Path, languages: &mut BTreeSet<String>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.take(MAX_SCAN_ENTRIES).flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let path = entry.path();
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let lang = match ext {
            "rs" => "rust",
            "py" => "python",
            "ts" | "tsx" => "typescript",
            "js" | "jsx" | "mjs" | "cjs" => "javascript",
            "go" => "go",
            "java" => "java",
            "kt" | "kts" => "kotlin",
            "rb" => "ruby",
            "c" | "h" => "c",
            "cpp" | "cc" | "cxx" | "hpp" => "cpp",
            "sh" => "shell",
            _ => continue,
        };
        languages.insert(lang.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn run_git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    fn guard_in(root: &Path) -> FolderGuard {
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        FolderGuard::new(
            home.join(".local/state/agent-orchestrator"),
            home.join(".config/agent-orchestrator"),
            Some(home),
        )
    }

    #[test]
    fn refuses_relative_missing_file_root_home_and_orch_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let state = &guard.forbidden_roots[0];
        let config = &guard.forbidden_roots[1];
        fs::create_dir_all(state.join("nested")).unwrap();
        fs::create_dir_all(config.join("control")).unwrap();

        let file = tmp.path().join("plain.txt");
        fs::write(&file, "hi").unwrap();
        let home = guard.home.as_ref().unwrap();
        let link_to_state = home.join("sneaky");
        symlink(state, &link_to_state).unwrap();

        for bad in [
            "".to_owned(),
            "relative/dir".to_owned(),
            "/tmp/has\0nul".to_owned(),
            tmp.path()
                .join("does-not-exist")
                .to_string_lossy()
                .into_owned(),
            file.to_string_lossy().into_owned(),
            "/".to_owned(),
            home.to_string_lossy().into_owned(),
            home.join(".local").to_string_lossy().into_owned(),
            home.join(".config").to_string_lossy().into_owned(),
            state.to_string_lossy().into_owned(),
            state.join("nested").to_string_lossy().into_owned(),
            config.to_string_lossy().into_owned(),
            config.join("control").to_string_lossy().into_owned(),
            link_to_state.to_string_lossy().into_owned(),
        ] {
            let info = inspect(&bad, &guard);
            assert_eq!(info.kind, FolderKind::Refused, "path {bad:?} -> {info:?}");
            assert_eq!(info.default_branch, None);
            assert_eq!(info.dirty_files, None);
            assert!(info.manifests.is_empty());
            assert!(info.languages.is_empty());
        }
    }

    #[test]
    fn classifies_empty_and_plain_folders_with_home_display() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let home = guard.home.as_ref().unwrap();

        let empty = home.join("work/new-app");
        fs::create_dir_all(&empty).unwrap();
        let info = inspect(empty.to_str().unwrap(), &guard);
        assert_eq!(info.kind, FolderKind::Empty);
        assert_eq!(info.path_display, "~/work/new-app");
        assert_eq!(info.default_branch, None);
        assert_eq!(info.dirty_files, None);
        assert!(info.manifests.is_empty());
        assert!(info.languages.is_empty());

        let plain = home.join("work/demo");
        fs::create_dir_all(&plain).unwrap();
        fs::write(plain.join("package.json"), "{}\n").unwrap();
        let info = inspect(plain.to_str().unwrap(), &guard);
        assert_eq!(info.kind, FolderKind::Plain);
        assert_eq!(info.path_display, "~/work/demo");
        assert_eq!(info.default_branch, None);
        assert_eq!(info.dirty_files, None);
        assert_eq!(info.manifests, vec!["package.json"]);
        assert_eq!(info.languages, vec!["javascript"]);

        // Adding tsconfig.json upgrades detection to typescript.
        fs::write(plain.join("tsconfig.json"), "{}\n").unwrap();
        let ts_info = inspect(plain.to_str().unwrap(), &guard);
        assert_eq!(ts_info.manifests, vec!["package.json", "tsconfig.json"]);
        assert_eq!(ts_info.languages, vec!["typescript"]);
    }

    #[test]
    fn classifies_git_repo_branch_dirty_count_and_manifests() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let repo = tmp.path().join("proj");
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "master"]);
        fs::write(repo.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        run_git(&repo, &["add", "Cargo.toml"]);
        run_git(&repo, &["commit", "-q", "-m", "init"]);

        let clean = inspect(repo.to_str().unwrap(), &guard);
        assert_eq!(clean.kind, FolderKind::Git);
        assert_eq!(clean.default_branch.as_deref(), Some("master"));
        assert_eq!(clean.dirty_files, Some(0));
        assert_eq!(clean.manifests, vec!["Cargo.toml"]);
        assert_eq!(clean.languages, vec!["rust"]);

        // One modified tracked file + one untracked file -> dirty_files == 2.
        fs::write(repo.join("Cargo.toml"), "[package]\nname = \"y\"\n").unwrap();
        fs::write(repo.join("notes.txt"), "draft\n").unwrap();
        let dirty = inspect(repo.to_str().unwrap(), &guard);
        assert_eq!(dirty.kind, FolderKind::Git);
        assert_eq!(dirty.dirty_files, Some(2));

        // Renamed staged file still counts as 1 dirty entry, not 2.
        run_git(&repo, &["add", "notes.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "add notes"]);
        run_git(&repo, &["mv", "notes.txt", "renamed.txt"]);
        let renamed = inspect(repo.to_str().unwrap(), &guard);
        assert_eq!(renamed.dirty_files, Some(2));
    }

    #[test]
    fn falls_back_to_source_file_extensions_without_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let dir = tmp.path().join("scripts");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/app.py"), "print(1)\n").unwrap();
        let info = inspect(dir.to_str().unwrap(), &guard);
        assert_eq!(info.kind, FolderKind::Plain);
        assert!(info.manifests.is_empty());
        assert_eq!(info.languages, vec!["python"]);
    }
}
