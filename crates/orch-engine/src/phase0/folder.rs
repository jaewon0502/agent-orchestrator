//! Folder classification for Screen 0 and `orch "<sentence>"` (`ux_query("folder", {path})`,
//! DESIGN.md §25.1, §27.5, §27.7).
//!
//! The resident manager's working directory differs from the caller's, so relative paths are
//! always classified as [`FolderKind::Refused`]. Any path inside or an ancestor of the orch
//! state root or configuration root (including `/` and `$HOME`), a non-directory, an unreadable
//! directory, or a directory owned by another user is also [`FolderKind::Refused`].

use std::collections::{BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};

use orch_contract::{FolderInfo, FolderKind};

use super::git::{self, Limits, Opts};

/// Maximum entries read per directory when scanning for manifests and languages.
const MAX_SCAN_ENTRIES: usize = 256;
/// Maximum symlink hops followed while resolving a forbidden root path.
const MAX_SYMLINK_HOPS: usize = 40;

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
        if let Some(home) = &self.home {
            match resolve_following_symlinks(home) {
                Ok(canon_home) if canon == canon_home => return true,
                Err(_) => return true,
                Ok(_) => {}
            }
        }
        for root in &self.forbidden_roots {
            match resolve_following_symlinks(root) {
                Ok(canon_root)
                    if canon.starts_with(&canon_root) || canon_root.starts_with(canon) =>
                {
                    return true;
                }
                // Fail closed if a forbidden root cannot be safely resolved (e.g. symlink loop).
                Err(_) => return true,
                Ok(_) => {}
            }
        }
        false
    }

    fn display(&self, path: &Path) -> String {
        if let Some(home) = &self.home
            && let Ok(canon_home) = resolve_following_symlinks(home)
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

/// Resolve symlinks along `path` even when the final target does not exist yet (e.g., a
/// dangling symlink from a config root into an existing project directory), failing closed on
/// symlink loops or unreadable link targets.
fn resolve_following_symlinks(path: &Path) -> std::io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path must be absolute",
        ));
    }
    let mut pending: VecDeque<OsString> = VecDeque::new();
    for comp in path.components() {
        match comp {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => pending.push_back(OsString::from("..")),
            Component::Normal(p) => pending.push_back(p.to_os_string()),
            Component::Prefix(_) => {}
        }
    }
    let mut resolved = PathBuf::from("/");
    let mut hops = 0usize;
    while let Some(part) = pending.pop_front() {
        if part == "." || part.is_empty() {
            continue;
        }
        if part == ".." {
            resolved.pop();
            continue;
        }
        resolved.push(&part);
        match fs::symlink_metadata(&resolved) {
            Ok(meta) if meta.file_type().is_symlink() => {
                hops += 1;
                if hops > MAX_SYMLINK_HOPS {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "too many symlink levels",
                    ));
                }
                let target = fs::read_link(&resolved)?;
                resolved.pop();
                let mut prepend = Vec::new();
                if target.is_absolute() {
                    resolved = PathBuf::from("/");
                }
                for comp in target.components() {
                    match comp {
                        Component::RootDir | Component::CurDir => {}
                        Component::ParentDir => prepend.push(OsString::from("..")),
                        Component::Normal(p) => prepend.push(p.to_os_string()),
                        Component::Prefix(_) => {}
                    }
                }
                for item in prepend.into_iter().rev() {
                    pending.push_front(item);
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(resolved)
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
        let display = resolve_following_symlinks(path)
            .map(|p| guard.display(&p))
            .unwrap_or_else(|_| sanitize_display(raw_path));
        return refused(display);
    };
    let display = guard.display(&canon);
    let Ok(meta) = fs::metadata(&canon) else {
        return refused(display);
    };
    if !meta.is_dir() || !owned_by_current_user(&meta) || guard.is_forbidden(&canon) {
        return refused(display);
    }
    // Check directory readability before invoking git so unreadable repos are refused.
    let Ok(mut entries) = fs::read_dir(&canon) else {
        return refused(display);
    };
    let has_any = entries.next().is_some();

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
        let dirty_files = git_dirty_files(&canon, git::STATUS);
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

    // Refuse broken git metadata at or above `canon` (e.g. a `.git` file pointing to a missing
    // worktree) so Screen 0 never offers `git init` or `here` inside a broken checkout.
    if canon
        .ancestors()
        .any(|ancestor| ancestor.join(".git").symlink_metadata().is_ok())
    {
        return refused(display);
    }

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

/// Every Screen 0 git command only reads the person's folder: `--no-optional-locks` keeps
/// `git status` from rewriting its index. `None` when git fails, runs past `limits.timeout` or
/// prints past `limits.max_stdout` (see [`git::run`]).
fn git_cmd(dir: &Path, args: &[&str], limits: Limits) -> Option<Vec<u8>> {
    git::run(
        dir,
        args,
        Opts {
            limits,
            read_only: true,
            config: &[],
        },
    )
}

fn git_toplevel(dir: &Path) -> Option<PathBuf> {
    let inside = git_cmd(dir, &["rev-parse", "--is-inside-work-tree"], git::REF)?;
    if String::from_utf8_lossy(&inside).trim() != "true" {
        return None;
    }
    let out = git_cmd(dir, &["rev-parse", "--show-toplevel"], git::REF)?;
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

/// A `--quiet` ref lookup: `Some(Some(stdout))` when git exits 0, `Some(None)` when it exits 1
/// (no such ref), `None` when git fails in any other way, runs past its deadline or prints past
/// its cap.
fn git_lookup(dir: &Path, args: &[&str]) -> Option<Option<String>> {
    let opts = Opts {
        limits: git::REF,
        read_only: true,
        config: &[],
    };
    match git::outcome(dir, args, opts)? {
        Ok(out) => Some(Some(String::from_utf8_lossy(&out).trim().to_owned())),
        Err(1) => Some(None),
        Err(_) => None,
    }
}

/// What `origin/HEAD` names when it points at a commit, else the branch `HEAD` is on, else
/// `main` or `master`. A ref git says is not there moves on to the next; a lookup that fails
/// leaves the branch unknown (`None`), since moving on would name a lower-ranked branch.
fn git_default_branch(dir: &Path) -> Option<String> {
    let origin_head = ["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"];
    if let Some(full) = git_lookup(dir, &origin_head)?
        && let Some(branch) = full.strip_prefix("refs/remotes/origin/")
        && !branch.is_empty()
    {
        let commit = format!("{full}^{{commit}}");
        if git_lookup(dir, &["rev-parse", "--verify", "--quiet", &commit])?.is_some() {
            return Some(branch.to_owned());
        }
    }
    if let Some(head) = git_lookup(dir, &["symbolic-ref", "--quiet", "HEAD"])?
        && let Some(branch) = head.strip_prefix("refs/heads/")
        && !branch.is_empty()
    {
        return Some(branch.to_owned());
    }
    for candidate in ["main", "master"] {
        let full = format!("refs/heads/{candidate}");
        if git_lookup(dir, &["show-ref", "--verify", "--quiet", &full])?.is_some() {
            return Some(candidate.to_owned());
        }
    }
    None
}

/// Changed and untracked paths of the work tree; `None` (unknown) when `git status` fails,
/// runs past `limits.timeout` or lists more than `limits.max_stdout` bytes.
fn git_dirty_files(dir: &Path, limits: Limits) -> Option<i64> {
    let out = git_cmd(
        dir,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        limits,
    )?;
    let mut count: i64 = 0;
    let mut iter = out.split(|&b| b == 0);
    while let Some(entry) = iter.next() {
        if entry.is_empty() {
            continue;
        }
        count += 1;
        // Rename/copy porcelain v1 -z entries emit a second NUL-terminated original path
        // when either the index (X) or worktree (Y) status column is R or C.
        if entry.len() >= 2 && (matches!(entry[0], b'R' | b'C') || matches!(entry[1], b'R' | b'C'))
        {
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
    use std::process::Command;
    use std::time::{Duration, Instant};

    fn run_git(dir: &Path, args: &[&str]) {
        let out = git::run(
            dir,
            args,
            Opts {
                limits: git::WHOLE_REPO,
                read_only: true,
                config: &["user.name=test", "user.email=test@example.com"],
            },
        );
        assert!(out.is_some(), "git {args:?} failed");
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

        // Missing path under $HOME still formats path_display with ~/ prefix (§27.7).
        let missing_home = home.join("missing");
        let missing_info = inspect(missing_home.to_str().unwrap(), &guard);
        assert_eq!(missing_info.kind, FolderKind::Refused);
        assert_eq!(missing_info.path_display, "~/missing");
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

        // Untracked files inside a new directory are counted individually (--untracked-files=all).
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join("src/a.rs"), "fn a() {}\n").unwrap();
        fs::write(repo.join("src/b.rs"), "fn b() {}\n").unwrap();
        let with_untracked = inspect(repo.to_str().unwrap(), &guard);
        assert_eq!(with_untracked.dirty_files, Some(4));

        // A tag with the same name as the branch still yields "master" (not "heads/master").
        run_git(&repo, &["tag", "master"]);
        let tagged = inspect(repo.to_str().unwrap(), &guard);
        assert_eq!(tagged.default_branch.as_deref(), Some("master"));

        // Dangling refs/remotes/origin/HEAD pointing to a nonexistent branch falls back to HEAD.
        run_git(
            &repo,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/gone",
            ],
        );
        let dangling_remote = inspect(repo.to_str().unwrap(), &guard);
        assert_eq!(dangling_remote.default_branch.as_deref(), Some("master"));

        // Subdirectory of a healthy git repository is classified as Git.
        let healthy_sub = inspect(repo.join("src").to_str().unwrap(), &guard);
        assert_eq!(healthy_sub.kind, FolderKind::Git, "{healthy_sub:?}");
        assert_eq!(healthy_sub.default_branch.as_deref(), Some("master"));

        // Broken `.git` file pointing to a missing worktree is Refused at root and in subdirs.
        let broken = tmp.path().join("broken-wt");
        fs::create_dir_all(broken.join("src")).unwrap();
        fs::create_dir_all(broken.join("empty")).unwrap();
        fs::write(broken.join(".git"), "gitdir: ../nonexistent-worktree\n").unwrap();
        fs::write(broken.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        fs::write(broken.join("src/a.rs"), "fn a() {}\n").unwrap();
        for path in [broken.clone(), broken.join("src"), broken.join("empty")] {
            let broken_info = inspect(path.to_str().unwrap(), &guard);
            assert_eq!(
                broken_info.kind,
                FolderKind::Refused,
                "path {path:?} -> {broken_info:?}"
            );
        }

        // Plain and empty folders outside the broken checkout keep their normal classification.
        let outside_plain = tmp.path().join("outside-plain");
        let outside_empty = tmp.path().join("outside-empty");
        fs::create_dir_all(&outside_plain).unwrap();
        fs::create_dir_all(&outside_empty).unwrap();
        fs::write(outside_plain.join("notes.txt"), "ok\n").unwrap();
        assert_eq!(
            inspect(outside_plain.to_str().unwrap(), &guard).kind,
            FolderKind::Plain
        );
        assert_eq!(
            inspect(outside_empty.to_str().unwrap(), &guard).kind,
            FolderKind::Empty
        );
    }

    #[test]
    fn counts_staged_and_intent_to_add_renames_as_single_dirty_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let repo = tmp.path().join("rename-repo");
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        let body = "alpha\nbeta\ngamma\ndelta\n";
        fs::write(repo.join("old.txt"), body).unwrap();
        run_git(&repo, &["add", "old.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "add old"]);

        // Worktree rename with `git add -N` produces ` R new.txt\0old.txt\0` (Y == 'R').
        fs::rename(repo.join("old.txt"), repo.join("new.txt")).unwrap();
        run_git(&repo, &["add", "-N", "new.txt"]);
        assert_eq!(inspect(repo.to_str().unwrap(), &guard).dirty_files, Some(1));

        // Adding a separate untracked file brings dirty count to 2.
        fs::write(repo.join("extra.txt"), "extra\n").unwrap();
        assert_eq!(inspect(repo.to_str().unwrap(), &guard).dirty_files, Some(2));
        fs::remove_file(repo.join("extra.txt")).unwrap();

        // Staged rename (`R  new.txt\0old.txt\0`, X == 'R') also counts as 1.
        run_git(&repo, &["add", "-A"]);
        assert_eq!(inspect(repo.to_str().unwrap(), &guard).dirty_files, Some(1));
    }

    #[test]
    fn inspect_does_not_modify_git_index_and_isolates_git_env() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let repo = tmp.path().join("clean-repo");
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        let tracked = repo.join("README.md");
        fs::write(&tracked, "hello\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(&repo, &["commit", "-q", "-m", "init"]);

        // Shift tracked file's mtime so git status without GIT_OPTIONAL_LOCKS=0 would refresh index.
        let file = fs::OpenOptions::new().write(true).open(&tracked).unwrap();
        let shifted = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        file.set_modified(shifted).unwrap();
        drop(file);

        let index_path = repo.join(".git/index");
        let before = fs::read(&index_path).unwrap();
        let info = inspect(repo.to_str().unwrap(), &guard);
        let after = fs::read(&index_path).unwrap();
        assert_eq!(info.kind, FolderKind::Git);
        assert_eq!(info.dirty_files, Some(0));
        assert_eq!(
            before, after,
            "read-only folder inspect must not rewrite .git/index"
        );

        // Run inspect() in a child process whose real OS environment has GIT_DIR / GIT_WORK_TREE
        // pointing at a second repository on another branch, and verify neither repo is affected.
        let other = tmp.path().join("other-repo");
        fs::create_dir_all(&other).unwrap();
        run_git(&other, &["init", "-q", "-b", "other-branch"]);
        fs::write(other.join("other.txt"), "x\n").unwrap();
        run_git(&other, &["add", "other.txt"]);
        run_git(&other, &["commit", "-q", "-m", "other"]);
        let other_index_before = fs::read(other.join(".git/index")).unwrap();
        let other_head_before = fs::read(other.join(".git/HEAD")).unwrap();

        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "phase0::folder::tests::child_inspect_under_polluted_git_env",
                "--nocapture",
            ])
            .env("GIT_DIR", other.join(".git"))
            .env("GIT_WORK_TREE", &other)
            .env("ORCH_TEST_POLLUTED_REPO", &repo)
            .env("ORCH_TEST_POLLUTED_ROOT", tmp.path())
            .status()
            .unwrap();
        assert!(status.success(), "child process check failed");
        assert_eq!(
            fs::read(other.join(".git/index")).unwrap(),
            other_index_before
        );
        assert_eq!(
            fs::read(other.join(".git/HEAD")).unwrap(),
            other_head_before
        );
        assert_eq!(fs::read(&index_path).unwrap(), before);
    }

    #[test]
    fn child_inspect_under_polluted_git_env() {
        let Ok(repo) = std::env::var("ORCH_TEST_POLLUTED_REPO") else {
            return;
        };
        let root = PathBuf::from(std::env::var("ORCH_TEST_POLLUTED_ROOT").unwrap());
        let guard = guard_in(&root);
        let info = inspect(&repo, &guard);
        assert_eq!(info.kind, FolderKind::Git, "{info:?}");
        assert_eq!(
            info.default_branch.as_deref(),
            Some("main"),
            "inherited GIT_DIR/GIT_WORK_TREE must not override target repo branch: {info:?}"
        );
        assert_eq!(info.dirty_files, Some(0));
    }

    #[test]
    fn a_ref_lookup_that_fails_leaves_the_default_branch_unknown_not_the_next_guess() {
        for case in [
            "origin-head-exits-128",
            "origin-head-never-exits",
            "show-ref-main-exits-128",
        ] {
            let fake = tempfile::tempdir().unwrap();
            assert!(
                git::testing::run_child_test(
                    "phase0::folder::tests::child_default_branch_under_a_failing_git",
                    fake.path(),
                    case,
                ),
                "{case}: the child test failed"
            );
        }
    }

    /// The test above in a child process whose PATH starts with a fake git.
    #[test]
    fn child_default_branch_under_a_failing_git() {
        let Some((fake, case)) = git::testing::child_case() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let repo = tmp.path().join("proj");
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("a.txt"), "a\n").unwrap();
        run_git(&repo, &["add", "a.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "init"]);
        run_git(&repo, &["branch", "master"]);
        let words = match case.as_str() {
            // origin/HEAD names main while HEAD is on another branch.
            "origin-head-exits-128" | "origin-head-never-exits" => {
                run_git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
                let origin_head = ["refs/remotes/origin/HEAD", "refs/remotes/origin/main"];
                run_git(&repo, &["symbolic-ref", origin_head[0], origin_head[1]]);
                run_git(&repo, &["checkout", "-q", "-b", "feature"]);
                "symbolic-ref --quiet refs/remotes/origin/HEAD"
            }
            // A detached HEAD with both main and master.
            "show-ref-main-exits-128" => {
                run_git(&repo, &["checkout", "-q", "--detach"]);
                "show-ref --verify --quiet refs/heads/main"
            }
            other => panic!("unknown case {other}"),
        };
        let path = repo.to_str().unwrap();
        let healthy = inspect(path, &guard);
        assert_eq!(healthy.default_branch.as_deref(), Some("main"), "{case}");

        let hang = case.ends_with("never-exits");
        git::testing::fail_git(&fake, words, hang);
        let deadline = Duration::from_secs(2);
        let cap = hang.then(|| git::testing::cap_deadlines(deadline));
        let started = Instant::now();
        let failing = inspect(path, &guard);
        let took = started.elapsed();
        drop(cap);
        git::testing::heal_git(&fake);
        if hang {
            assert!(took >= deadline, "{case}: returned after {took:?}");
        }
        assert_eq!(failing.kind, FolderKind::Git, "{case}: {failing:?}");
        assert_eq!(failing.default_branch, None, "{case}: {failing:?}");
        assert_eq!(inspect(path, &guard), healthy, "{case}");
    }

    #[test]
    fn refuses_parent_of_dangling_symlink_config_root_and_unreadable_git_repo() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let project = tmp.path().join("project");
        fs::create_dir_all(home.join(".config")).unwrap();
        fs::create_dir_all(&project).unwrap();
        // Config root is a symlink pointing to a not-yet-created subdir inside `project`.
        let config_link = home.join(".config/agent-orchestrator");
        symlink(project.join("future"), &config_link).unwrap();
        let guard = FolderGuard::new(
            home.join(".local/state/agent-orchestrator"),
            config_link,
            Some(home),
        );
        let info = inspect(project.to_str().unwrap(), &guard);
        assert_eq!(
            info.kind,
            FolderKind::Refused,
            "parent of dangling symlink config root must be refused: {info:?}"
        );

        // Unreadable git repository must be refused before running git.
        let secret_repo = tmp.path().join("secret-repo");
        fs::create_dir_all(&secret_repo).unwrap();
        run_git(&secret_repo, &["init", "-q", "-b", "main"]);
        fs::set_permissions(&secret_repo, fs::Permissions::from_mode(0o000)).unwrap();
        let still_readable = fs::read_dir(&secret_repo).is_ok();
        if !still_readable {
            let info = inspect(secret_repo.to_str().unwrap(), &guard);
            fs::set_permissions(&secret_repo, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(info.kind, FolderKind::Refused, "{info:?}");
        } else {
            fs::set_permissions(&secret_repo, fs::Permissions::from_mode(0o700)).unwrap();
        }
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

    #[test]
    fn dirty_count_is_unknown_when_status_prints_past_its_cap_or_never_exits() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        for i in 0..20 {
            fs::write(repo.join(format!("u{i:02}.txt")), "x\n").unwrap();
        }
        // Twenty `?? uNN.txt\0` records of 11 bytes: exactly 220 bytes fit, 219 do not.
        assert_eq!(git_dirty_files(&repo, git::STATUS), Some(20));
        let cap = |max_stdout| Limits {
            max_stdout,
            ..git::STATUS
        };
        assert_eq!(git_dirty_files(&repo, cap(220)), Some(20));
        assert_eq!(git_dirty_files(&repo, cap(219)), None);

        // A FIFO named .gitignore: git status blocks opening it, as no writer ever comes.
        let fifo = repo.join(".gitignore");
        git::testing::mkfifo(&fifo);
        let _release = git::testing::release_fifo_after(&fifo, Duration::from_secs(20));
        let limits = Limits {
            timeout: Duration::from_secs(1),
            ..git::STATUS
        };
        let started = Instant::now();
        assert_eq!(git_dirty_files(&repo, limits), None);
        let took = started.elapsed();
        assert!(
            took >= limits.timeout && took < limits.timeout + Duration::from_secs(8),
            "returned after {took:?}"
        );
        assert_eq!(git::testing::running_with(tmp.path()), Vec::<String>::new());
    }

    #[test]
    fn inspect_never_runs_the_fsmonitor_or_hooks_the_folder_config_names() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let guard = guard_in(tmp.path());
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("a.txt"), "a\n").unwrap();
        run_git(&repo, &["add", "a.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "init"]);

        let marker = tmp.path().join("ran.log");
        let program = tmp.path().join("program.sh");
        fs::write(
            &program,
            format!("#!/bin/sh\necho \"$0\" >> '{}'\nexit 1\n", marker.display()),
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let hooks = tmp.path().join("hooks");
        fs::create_dir_all(&hooks).unwrap();
        for hook in ["post-index-change", "reference-transaction"] {
            symlink(&program, hooks.join(hook)).unwrap();
        }
        let program = program.to_str().unwrap();
        run_git(&repo, &["config", "core.fsmonitor", program]);
        run_git(
            &repo,
            &["config", "core.hooksPath", hooks.to_str().unwrap()],
        );
        // A stale mtime makes git status refresh the index, which asks the fsmonitor.
        let file = fs::OpenOptions::new()
            .write(true)
            .open(repo.join("a.txt"))
            .unwrap();
        file.set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
        drop(file);

        let info = inspect(repo.to_str().unwrap(), &guard);
        assert_eq!(info.kind, FolderKind::Git, "{info:?}");
        assert_eq!(info.dirty_files, Some(0));
        assert!(
            !marker.exists(),
            "folder config ran: {:?}",
            fs::read_to_string(&marker)
        );
    }
}
