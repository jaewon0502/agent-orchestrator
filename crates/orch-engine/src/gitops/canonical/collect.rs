//! Work trees of [`Canonical`] (§7.1, §7.3): writing a tree out for a worker
//! (`materialize`), reading the worker's files back (`collect_tree`, `snapshot_wip`),
//! what collection leaves out (`uncollected`, `wholly_ignored`) and the read-only snapshot
//! of R0 roles (`archive_snapshot`).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use super::super::check::{
    CommitIdentity, FIXED_DATE, WIP_PREFIX, check_attempt_id, check_ref, check_rev,
};
use super::super::runner::{Run, SLOW_TIMEOUT, absolute};
use super::super::spelling;
use super::super::stream::{GitPipe, Stream};
use super::super::worktree::{
    CollectError, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_FILES, DEFAULT_MAX_NEW_BYTES,
    DEFAULT_MAX_READ_BYTES, DirWriter, FAST_IMPORT_UNPACK_LIMIT, IGNORE_CHECK_MAX_FILES,
    LIST_TIMEOUT, MAX_LIST_BYTES, SnapshotError, SnapshotResult, UNCOLLECTED_MAX_PATHS,
    UNCOLLECTED_SKIP_DIRS, UNCOLLECTED_WALK_MAX, UNTRACKED_EXCLUDES, Uncollected, WipSnapshot,
    blocking_ignore_file, glob_root, is_git_component, kept_without_collisions, link_into,
    os_error_text, path_bytes, prepare_empty_dir, read_worktree_entry, safe_extract_tar, shown,
    sys, tree_parts, under_any,
};
use super::super::{EXEC_MODE, FILE_MODE, GITLINK_MODE, SYMLINK_MODE};
use super::{Canonical, CanonicalError, CatFile, Result, TreeEntry, ascii_line, git_note};
use crate::gitops::runner::fmt_g;

/// A predicate on tree paths (`base.workspace_rule_hider`, §7.2, §9.3).
pub type PathFilter<'a> = &'a dyn Fn(&OsStr) -> bool;

/// Options of [`Canonical::collect_tree`].
#[derive(Clone, Copy)]
pub struct CollectOpts<'a> {
    /// The attempt's start tree: its tracked paths are the ones read.
    pub base_tree: Option<&'a str>,
    pub max_file_bytes: u64,
    pub max_files: usize,
    pub max_new_bytes: u64,
    pub max_read_bytes: u64,
    /// The `hide` of [`Canonical::materialize`]: a path it matches in `hidden_tree` (default
    /// `base_tree`) that is missing from the work tree keeps that tree's entry.
    pub keep_hidden: Option<PathFilter<'a>>,
    pub hidden_tree: Option<&'a str>,
    /// New files that are not the worker's: they are left out of the tree.
    pub leave_out: Option<PathFilter<'a>>,
    /// Dirs the worker's file tools may not read: a new or changed symlink into one of
    /// them, and not into the work tree, refuses the tree.
    pub refuse_links_into: &'a [PathBuf],
}

impl Default for CollectOpts<'_> {
    fn default() -> Self {
        Self {
            base_tree: None,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_files: DEFAULT_MAX_FILES,
            max_new_bytes: DEFAULT_MAX_NEW_BYTES,
            max_read_bytes: DEFAULT_MAX_READ_BYTES,
            keep_hidden: None,
            hidden_tree: None,
            leave_out: None,
            refuse_links_into: &[],
        }
    }
}

/// Stores blobs through one running `git fast-import`.
struct BlobWriter<'p> {
    pipe: &'p mut GitPipe,
}

impl BlobWriter<'_> {
    fn write(&mut self, data: &[u8]) -> Result<()> {
        let stdin = self.pipe.stdin()?;
        stdin.write_all(format!("blob\ndata {}\n", data.len()).as_bytes())?;
        stdin.write_all(data)?;
        stdin.write_all(b"\n")?;
        Ok(())
    }
}

/// Where one pass of collection stands, so the blob writer can start only when the first
/// new blob turns up and the pass goes on inside it.
struct Pass<'a> {
    root: &'a Path,
    root_fd: i32,
    opts: CollectOpts<'a>,
    todo: Vec<OsString>,
    next: usize,
    tracked: &'a BTreeMap<OsString, TreeEntry>,
    hidden: &'a BTreeMap<OsString, TreeEntry>,
    gitlinks: &'a BTreeMap<OsString, TreeEntry>,
    entries: BTreeMap<OsString, TreeEntry>,
    kept: BTreeMap<OsString, TreeEntry>,
    queued: BTreeSet<String>,
    new_bytes: u64,
    read_bytes: u64,
}

impl Pass<'_> {
    /// Reads paths until the end, or until a new blob must be stored and there is no
    /// `write`: that blob is then handed back (already counted and listed).
    fn run(
        &mut self,
        repo: &Canonical,
        check: &mut CatFile<'_>,
        mut write: Option<&mut BlobWriter<'_>>,
    ) -> Result<Option<Vec<u8>>> {
        while self.next < self.todo.len() {
            let path = self.todo[self.next].clone();
            self.next += 1;
            let bytes = path.as_bytes();
            if bytes.ends_with(b"/")
                || bytes
                    .split(|b| *b == b'/')
                    .any(|c| matches!(c, b"" | b"." | b"..") || is_git_component(c))
            {
                continue;
            }
            if under_any(bytes, self.gitlinks.keys()) {
                continue;
            }
            let Some((mode, data)) =
                read_worktree_entry(self.root_fd, bytes, self.opts.max_file_bytes)?
            else {
                if let Some(e) = self.hidden.get(&path) {
                    self.kept.insert(path, e.clone());
                }
                continue;
            };
            let oid = repo.blob_id(&data)?;
            if self.tracked.get(&path).is_none_or(|e| e.oid != oid) {
                // Only what the worker wrote counts: unchanged start-tree files are
                // bounded by the start tree.
                if mode == SYMLINK_MODE
                    && link_into(self.root, bytes, &data, self.opts.refuse_links_into)
                {
                    return Err(CollectError::refused(format!(
                        "symlink {} points into a dir workers may not read",
                        shown(bytes)
                    ))
                    .into());
                }
                self.read_bytes += data.len() as u64;
                if self.read_bytes > self.opts.max_read_bytes {
                    return Err(CollectError::refused(format!(
                        "new or changed files to collect are over {} bytes",
                        self.opts.max_read_bytes
                    ))
                    .into());
                }
            }
            // The running fast-import is not visible to `check`: `queued` keeps identical
            // content (copies, hard links) from being written twice.
            let mut pending = None;
            if !self.queued.contains(&oid) && !check.exists(&oid)? {
                self.new_bytes += data.len() as u64;
                if self.new_bytes > self.opts.max_new_bytes {
                    return Err(CollectError::refused(format!(
                        "new content to collect is over {} bytes",
                        self.opts.max_new_bytes
                    ))
                    .into());
                }
                self.queued.insert(oid.clone());
                pending = Some(data);
            }
            self.entries.insert(
                path,
                TreeEntry {
                    mode: mode.to_owned(),
                    kind: "blob".to_owned(),
                    oid,
                },
            );
            if let Some(data) = pending {
                match write.as_deref_mut() {
                    Some(w) => w.write(&data)?,
                    None => return Ok(Some(data)),
                }
            }
        }
        Ok(None)
    }
}

impl Canonical {
    /// Blobs written through one `git fast-import` straight into this repository's object
    /// store (no plain copy a worker could read). A [`CollectError`] from the body (raised
    /// between blobs) still ends the import with `done`, so what went in stays stored for
    /// the next pass; any other error kills it.
    fn blob_writer<T>(&self, body: impl FnOnce(&mut BlobWriter<'_>) -> Result<T>) -> Result<T> {
        let limit = format!("fastimport.unpackLimit={FAST_IMPORT_UNPACK_LIMIT}");
        let got = self.git.stream(
            &["fast-import", "--quiet", "--done"],
            &Stream {
                git_dir: Some(&self.path),
                stdin: true,
                timeout: Some(SLOW_TIMEOUT),
                config: &[&limit],
                ..Stream::default()
            },
            None,
            |pipe| -> Result<std::result::Result<T, CollectError>> {
                let got = match body(&mut BlobWriter { pipe }) {
                    Ok(v) => Ok(v),
                    Err(CanonicalError::Collect(e)) => Err(e),
                    Err(e) => return Err(e),
                };
                pipe.stdin()?.write_all(b"done\n")?;
                Ok(got)
            },
        )?;
        Ok(got?)
    }

    /// Writes the files of `tree` into an empty `dest` and gives it its own `.git`: files
    /// byte for byte from the blobs, symlinks as symlinks, gitlinks as empty directories;
    /// the `.git` gets a copy of the tree's objects through a pack and one commit of exactly
    /// that tree by the manager identity, checked out on `branch`. Returns that commit.
    ///
    /// `hide`: tree paths left out, of the files and of the commit (workspace rule files a
    /// CLI would put into the model, §7.2, §9.3).
    ///
    /// # Errors
    /// A bad revision or branch, `dest` not an empty directory, git or the file system
    /// failing.
    /// Write `tree`'s files under the new empty directory `dest`, from raw
    /// blobs, with no repository: a check copy needs only the files.
    pub fn write_files(&self, tree: &str, dest: &Path) -> Result<()> {
        let root = prepare_empty_dir(dest, 0o755)?;
        let entries = self.ls_tree(tree)?;
        self.write_entries(&root, &entries)
    }

    fn write_entries(&self, root: &Path, entries: &BTreeMap<OsString, TreeEntry>) -> Result<()> {
        let mut writer = DirWriter::new(root, 0o755)?;
        self.cat_file(false, |cat| {
            for (path, e) in entries {
                let parts = tree_parts(path.as_bytes())?;
                if e.mode == GITLINK_MODE {
                    writer.mkdir(&parts)?;
                } else if e.mode == SYMLINK_MODE {
                    writer.symlink(&parts, &cat.read(&e.oid)?)?;
                } else {
                    let mode = if e.mode == EXEC_MODE { 0o755 } else { 0o644 };
                    let mut out = writer.create(&parts, mode)?;
                    cat.chunks(&e.oid, |c| out.write_all(c))?;
                }
            }
            Ok(())
        })
    }

    pub fn materialize(
        &self,
        tree: &str,
        dest: &Path,
        branch: &str,
        hide: Option<PathFilter<'_>>,
    ) -> Result<String> {
        let mut tree = self.tree_of(tree)?;
        check_ref(&format!("refs/heads/{branch}"))?;
        let root = prepare_empty_dir(dest, 0o755)?;
        let mut entries = self.ls_tree(&tree)?;
        if let Some(hide) = hide {
            let shown: BTreeMap<OsString, TreeEntry> = entries
                .iter()
                .filter(|(p, _)| !hide(p))
                .map(|(p, e)| (p.clone(), e.clone()))
                .collect();
            if shown.len() != entries.len() {
                tree = self.write_tree(&shown)?;
                entries = shown;
            }
        }
        self.write_entries(&root, &entries)?;
        let g = &self.git;
        let initial = format!("--initial-branch={branch}");
        g.run(
            &[
                OsStr::new("init"),
                OsStr::new("-q"),
                OsStr::new("--template="),
                OsStr::new(&initial),
                root.as_os_str(),
            ],
            &Run::default(),
        )?;
        let worker_git = root.join(".git");
        let objects = self
            .run(
                &["rev-list", "--objects", &tree],
                Run {
                    timeout: Some(SLOW_TIMEOUT),
                    ..Run::default()
                },
            )?
            .stdout;
        let pack = self
            .run(
                &["pack-objects", "--stdout", "-q"],
                Run {
                    input: Some(&objects),
                    timeout: Some(SLOW_TIMEOUT),
                    ..Run::default()
                },
            )?
            .stdout;
        fn at<'a>(git_dir: &'a Path, input: Option<&'a [u8]>) -> Run<'a> {
            Run {
                git_dir: Some(git_dir),
                input,
                timeout: Some(SLOW_TIMEOUT),
                ..Run::default()
            }
        }
        let at_worker = |input| at(&worker_git, input);
        g.run(&["index-pack", "--stdin"], &at_worker(Some(&pack)))?;
        let env = CommitIdentity::manager().env(Some(FIXED_DATE));
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let commit = ascii_line(
            &g.run(
                &["commit-tree", "--no-gpg-sign", &tree],
                &Run {
                    env: &env,
                    ..at_worker(Some(b"orch: start tree\n"))
                },
            )?
            .stdout,
        );
        let head = format!("refs/heads/{branch}");
        g.run(&["update-ref", &head, &commit, ""], &at_worker(None))?;
        g.run(
            &["read-tree", &commit],
            &Run {
                work_tree: Some(&root),
                ..at_worker(None)
            },
        )?;
        g.run(
            &["update-index", "-q", "--refresh"],
            &Run {
                work_tree: Some(&root),
                ok: &[0, 1],
                ..at_worker(None)
            },
        )?;
        Ok(commit)
    }

    /// Untracked, not ignored paths of `workdir` as `git add -A` would see them, less
    /// [`UNTRACKED_EXCLUDES`]. Only names are listed (no filter or hook runs); the list is
    /// read as it comes and refused past `limit` names or [`MAX_LIST_BYTES`]. A directory
    /// git cannot open is refused, not skipped.
    fn untracked(
        &self,
        workdir: &Path,
        base_tree: Option<&str>,
        limit: usize,
    ) -> Result<BTreeSet<OsString>> {
        let mut warnings = Vec::new();
        let names = self.temp_index(|index| {
            if let Some(base) = base_tree {
                self.run(
                    &["read-tree", base],
                    Run {
                        index_file: Some(index),
                        ..Run::default()
                    },
                )?;
            }
            let excludes: Vec<String> = UNTRACKED_EXCLUDES
                .iter()
                .map(|p| format!("--exclude={p}"))
                .collect();
            let mut args = vec!["ls-files", "-z", "--others", "--exclude-standard"];
            args.extend(excludes.iter().map(String::as_str));
            let listed = self.git.stream(
                &args,
                &Stream {
                    git_dir: Some(&self.path),
                    work_tree: Some(workdir),
                    index_file: Some(index),
                    timeout: Some(LIST_TIMEOUT),
                    ..Stream::default()
                },
                Some(&mut warnings),
                |pipe| -> Result<BTreeSet<OsString>> {
                    let mut names = BTreeSet::new();
                    let mut size = 0;
                    let mut rest = Vec::new();
                    let mut buf = vec![0u8; 1 << 16];
                    loop {
                        let n = std::io::Read::read(pipe.stdout(), &mut buf)?;
                        if n == 0 {
                            break;
                        }
                        size += n;
                        if size > MAX_LIST_BYTES {
                            return Err(CollectError::refused(format!(
                                "untracked file list longer than {MAX_LIST_BYTES} bytes"
                            ))
                            .into());
                        }
                        rest.extend_from_slice(&buf[..n]);
                        let mut parts: Vec<Vec<u8>> =
                            rest.split(|b| *b == 0).map(<[u8]>::to_vec).collect();
                        rest = parts.pop().unwrap_or_default();
                        names.extend(
                            parts
                                .into_iter()
                                .filter(|p| !p.is_empty())
                                .map(OsString::from_vec),
                        );
                        if names.len() > limit {
                            return Err(CollectError::refused(format!(
                                "too many files to collect: over {limit} untracked"
                            ))
                            .into());
                        }
                    }
                    if !rest.is_empty() {
                        names.insert(OsString::from_vec(rest));
                    }
                    Ok(names)
                },
            );
            match listed {
                Err(CanonicalError::Git(e)) if e.timed_out() => Err(CollectError::retry(format!(
                    "listing untracked files took over {}s (a FIFO named .gitignore, or HEAD \
                     in a nested .git, blocks git)",
                    fmt_g(LIST_TIMEOUT.as_secs_f64())
                ))
                .into()),
                other => other,
            }
        })?;
        for line in byte_lines(&warnings) {
            if line.windows(24).any(|w| w == b"could not open directory") {
                // Permission denied is the tree itself; anything else may be a race.
                let message = format!(
                    "cannot list the work tree: {}",
                    String::from_utf8_lossy(line)
                );
                return Err(if line.ends_with(b"Permission denied") {
                    CollectError::refused(message)
                } else {
                    CollectError::retry(message)
                }
                .into());
            }
        }
        Ok(names)
    }

    /// The tree of the files in `workdir`, read by the manager (§7.1 R1): the tracked
    /// paths of the start tree plus untracked, not ignored files, read without following
    /// symlinks and stored raw. The work tree's own `.git` is never used. Gitlinks of the
    /// start tree are kept as they are and nothing under them is read; any `.git`
    /// component is skipped. New blobs are written once each, at most `max_new_bytes` in
    /// all; at most `max_read_bytes` of new or changed content are read.
    ///
    /// # Errors
    /// [`CollectError`] when the tree cannot be read or is over a limit
    /// (`refused` when the tree itself is the cause); git failing.
    pub fn collect_tree(&self, workdir: &Path, opts: &CollectOpts<'_>) -> Result<String> {
        let root = absolute(workdir);
        // The root itself must be a real directory, not a symlink.
        let root_fd = sys::open_path(&root, sys::O_DIR).map_err(|e| {
            CollectError::retry(format!(
                "cannot open work tree: {}",
                os_error_text(&e, &root)
            ))
        })?;
        let base = opts.base_tree.map(|t| self.tree_of(t)).transpose()?;
        let tracked = match &base {
            Some(b) => self.ls_tree(b)?,
            None => BTreeMap::new(),
        };
        let mut hidden = BTreeMap::new();
        if let Some(keep) = opts.keep_hidden {
            let src = match opts.hidden_tree {
                Some(t) => self.ls_tree(&self.tree_of(t)?)?,
                None => tracked.clone(),
            };
            hidden = src
                .into_iter()
                .filter(|(p, e)| e.mode != GITLINK_MODE && keep(p))
                .collect();
        }
        let gitlinks: BTreeMap<OsString, TreeEntry> = tracked
            .iter()
            .filter(|(_, e)| e.mode == GITLINK_MODE)
            .map(|(p, e)| (p.clone(), e.clone()))
            .collect();
        let known: BTreeSet<OsString> = tracked
            .iter()
            .filter(|(_, e)| e.mode != GITLINK_MODE)
            .map(|(p, _)| p.clone())
            .chain(hidden.keys().cloned())
            .collect();
        if known.len() > opts.max_files {
            return Err(CollectError::refused(format!(
                "too many files to collect: {} > {}",
                known.len(),
                opts.max_files
            ))
            .into());
        }
        if let Some(fifo) = blocking_ignore_file(root_fd.as_raw_fd(), &known) {
            return Err(CollectError::refused(format!(
                "{fifo} is not a regular file (git would block reading it)"
            ))
            .into());
        }
        let mut more = self.untracked(&root, base.as_deref(), opts.max_files - known.len())?;
        more.retain(|p| opts.leave_out.is_none_or(|out| !out(p)));
        let candidates = spelling::respell(root_fd.as_raw_fd(), known, &hidden, more);
        let mut pass = Pass {
            root: &root,
            root_fd: root_fd.as_raw_fd(),
            opts: *opts,
            todo: candidates.into_iter().collect(),
            next: 0,
            tracked: &tracked,
            hidden: &hidden,
            gitlinks: &gitlinks,
            entries: gitlinks.clone(),
            kept: BTreeMap::new(),
            queued: BTreeSet::new(),
            new_bytes: 0,
            read_bytes: 0,
        };
        self.cat_file(true, |check| {
            if let Some(first) = pass.run(self, check, None)? {
                self.blob_writer(|w| {
                    w.write(&first)?;
                    pass.run(self, check, Some(w)).map(|_| ())
                })?;
            }
            Ok(())
        })?;
        drop(root_fd);
        let mut entries = pass.entries;
        let kept = kept_without_collisions(&pass.kept, &entries);
        entries.extend(kept);
        self.write_tree(&entries)
    }

    /// What [`Self::collect_tree`] leaves out of `workdir` (DN-22): untracked ignored files
    /// and directories (`dir/`, not entered) and nested repositories (`dir/`), with
    /// `base_tree` as the tracked set. Tool caches are left out; `keep` (a path, `dir/` for
    /// a directory) narrows the rest. Reads names and sizes only, never contents.
    ///
    /// # Errors
    /// A bad revision, or git failed.
    pub fn uncollected(
        &self,
        workdir: &Path,
        base_tree: &str,
        keep: Option<PathFilter<'_>>,
        max_paths: usize,
    ) -> Result<Uncollected> {
        let root = absolute(workdir);
        let mut found = BTreeSet::new();
        self.temp_index(|index| {
            self.run(
                &["read-tree", check_rev(base_tree)?],
                Run {
                    index_file: Some(index),
                    ..Run::default()
                },
            )?;
            // Ignored paths (a whole ignored directory as one "dir/"), then the untracked
            // listing, where a nested repository is the one "dir/" entry git gives.
            let listings: [(&[&str], bool); 2] =
                [(&["--ignored", "--directory"], false), (&[], true)];
            for (extra, dirs_only) in listings {
                let mut args = vec!["ls-files", "-z", "--others", "--exclude-standard"];
                args.extend_from_slice(extra);
                let out = self
                    .run(
                        &args,
                        Run {
                            index_file: Some(index),
                            work_tree: Some(&root),
                            timeout: Some(LIST_TIMEOUT),
                            ..Run::default()
                        },
                    )?
                    .stdout;
                for raw in out.split(|b| *b == 0) {
                    if raw.is_empty() || (dirs_only && !raw.ends_with(b"/")) {
                        continue;
                    }
                    let mut trimmed = raw;
                    while let Some(r) = trimmed.strip_suffix(b"/") {
                        trimmed = r;
                    }
                    if trimmed.split(|b| *b == b'/').any(|c| {
                        UNCOLLECTED_SKIP_DIRS.iter().any(|s| s.as_bytes() == c)
                            || is_git_component(c)
                    }) {
                        continue;
                    }
                    let path = OsStr::from_bytes(raw);
                    if keep.is_none_or(|k| k(path)) {
                        found.insert(path.to_owned());
                    }
                }
            }
            Ok(())
        })?;
        let paths: Vec<OsString> = found.into_iter().collect();
        let mut size = 0;
        if let Ok(root_fd) = sys::open_path(&root, sys::O_DIR) {
            let mut budget = UNCOLLECTED_WALK_MAX;
            for p in &paths {
                if budget == 0 {
                    break;
                }
                size += path_bytes(root_fd.as_raw_fd(), p.as_bytes(), &mut budget);
            }
        }
        Ok(Uncollected {
            more: paths.len().saturating_sub(max_paths),
            paths: paths.into_iter().take(max_paths).collect(),
            bytes: size,
        })
    }

    /// [`Self::uncollected`] with [`UNCOLLECTED_MAX_PATHS`].
    ///
    /// # Errors
    /// As [`Self::uncollected`].
    pub fn uncollected_default(
        &self,
        workdir: &Path,
        base_tree: &str,
        keep: Option<PathFilter<'_>>,
    ) -> Result<Uncollected> {
        self.uncollected(workdir, base_tree, keep, UNCOLLECTED_MAX_PATHS)
    }

    /// The `globs` (a card's `owns_paths`) under which a snapshot can never collect a file
    /// (DN-22): the glob's literal root is ignored by `tree`'s .gitignore files or this
    /// repository's `info/exclude`, and `tree` tracks nothing there. A glob without a
    /// literal root never is. A tree with more than [`IGNORE_CHECK_MAX_FILES`] .gitignore
    /// files is not checked.
    ///
    /// # Errors
    /// A bad revision, an unsafe tree path, git or the file system failing.
    pub fn wholly_ignored<S: AsRef<str>>(&self, tree: &str, globs: &[S]) -> Result<Vec<String>> {
        let mut roots: Vec<(String, String)> = Vec::new();
        for g in globs {
            let g = g.as_ref();
            if let Some(r) = glob_root(g) {
                match roots.iter_mut().find(|(k, _)| k == g) {
                    Some(slot) => slot.1 = r,
                    None => roots.push((g.to_owned(), r)),
                }
            }
        }
        if roots.is_empty() {
            return Ok(Vec::new());
        }
        let entries = self.ls_tree(tree)?;
        let tracked = |root: &str| {
            if root.ends_with('/') {
                entries
                    .keys()
                    .any(|p| p.as_bytes().starts_with(root.as_bytes()))
            } else {
                entries.contains_key(OsStr::new(root))
            }
        };
        roots.retain(|(_, r)| !tracked(r));
        // A symlinked .gitignore is not read by git (nor written here).
        let ignores: Vec<&OsString> = entries
            .iter()
            .filter(|(p, e)| {
                p.as_bytes().rsplit(|b| *b == b'/').next() == Some(b".gitignore")
                    && (e.mode == FILE_MODE || e.mode == EXEC_MODE)
            })
            .map(|(p, _)| p)
            .collect();
        if roots.is_empty() || ignores.len() > IGNORE_CHECK_MAX_FILES {
            return Ok(Vec::new());
        }
        let res = self.temp_index(|index| {
            // check-ignore reads .gitignore files from a work tree: only they are written.
            let wt = index.parent().unwrap_or(Path::new("/")).join("wt");
            std::fs::DirBuilder::new().mode(0o700).create(&wt)?;
            self.cat_file(false, |cat| {
                for p in &ignores {
                    let parts = tree_parts(p.as_bytes())?;
                    let Some((leaf, dirs)) = parts.split_last() else {
                        continue;
                    };
                    let mut d = wt.clone();
                    for c in dirs {
                        d.push(OsStr::from_bytes(c));
                    }
                    std::fs::create_dir_all(&d)?;
                    std::fs::write(d.join(OsStr::from_bytes(leaf)), cat.read(&entries[*p].oid)?)?;
                }
                Ok(())
            })?;
            let mut input = Vec::new();
            let mut seen = BTreeSet::new();
            for (_, r) in &roots {
                if seen.insert(r.as_str()) {
                    input.extend_from_slice(r.as_bytes());
                    input.push(0);
                }
            }
            Ok(self.run(
                &["check-ignore", "--no-index", "--stdin", "-z"],
                Run {
                    work_tree: Some(&wt),
                    input: Some(&input),
                    ok: &[0, 1],
                    ..Run::default()
                },
            )?)
        })?;
        let hit: BTreeSet<&[u8]> = res
            .stdout
            .split(|b| *b == 0)
            .filter(|x| !x.is_empty())
            .collect();
        Ok(roots
            .into_iter()
            .filter(|(_, r)| hit.contains(r.as_bytes()))
            .map(|(g, _)| g)
            .collect())
    }

    /// Collector snapshot to `refs/orch/wip/<attempt>` (§7.3): one commit whose parent is
    /// `base_commit` (not a chain). `start_tree` (default: the base commit's tree) is the
    /// tracked set. When the tree has not changed since the last snapshot the ref stays.
    /// `tree`: the work tree already collected, so a caller can read a large work tree
    /// before it takes the repository lock.
    ///
    /// # Errors
    /// A bad id or revision, collection failing, or the ref moving meanwhile.
    pub fn snapshot_wip(
        &self,
        workdir: &Path,
        attempt_id: &str,
        base_commit: &str,
        start_tree: Option<&str>,
        tree: Option<&str>,
    ) -> Result<WipSnapshot> {
        let r = format!("{WIP_PREFIX}{}", check_attempt_id(attempt_id)?);
        let base = self.rev_parse(&format!("{}^{{commit}}", check_rev(base_commit)?))?;
        let start = match start_tree {
            Some(t) => self.tree_of(t)?,
            None => self.tree_of(&base)?,
        };
        let tree = match tree {
            None => self.collect_tree(
                workdir,
                &CollectOpts {
                    base_tree: Some(&start),
                    ..CollectOpts::default()
                },
            )?,
            Some(t) => self.tree_of(t)?,
        };
        let prev = self.ref_value(&r)?;
        let prev_tree = prev.as_deref().map(|p| self.tree_of(p)).transpose()?;
        if let (Some(prev), Some(prev_tree)) = (&prev, &prev_tree)
            && *prev_tree == tree
        {
            return Ok(WipSnapshot {
                commit: prev.clone(),
                tree,
                changed: false,
            });
        }
        let changed = tree != *prev_tree.as_ref().unwrap_or(&start);
        let commit = self.commit_tree(
            &tree,
            &[&base],
            &format!("orch: wip {attempt_id}"),
            None,
            None,
        )?;
        if !self.update_ref_cas(&r, &commit, prev.as_deref())? {
            return Err(git_note(
                &["git", "update-ref", &r],
                b"",
                "wip ref moved during snapshot (lock not held?)".into(),
            )
            .into());
        }
        Ok(WipSnapshot {
            commit,
            tree,
            changed,
        })
    }

    /// Read-only snapshot for R0 roles (§7.1): `git archive` extracted safely. Symlinks,
    /// hardlinks, devices and FIFOs are not extracted; files are 0644, directories 0755.
    /// The tree is archived without its `.gitattributes` files (`export-ignore` and
    /// `export-subst` would let a worker hide a file from the judge), those are written
    /// from their blobs, and every file is checked against its blob id.
    ///
    /// # Errors
    /// [`SnapshotError`] for a mismatch, an unsafe name or a missing file; a bad revision,
    /// git or the file system failing.
    pub fn archive_snapshot(
        &self,
        tree_or_commit: &str,
        dest: &Path,
        hide: Option<PathFilter<'_>>,
    ) -> Result<SnapshotResult> {
        let mut tree = self.tree_of(tree_or_commit)?;
        let mut entries = self.ls_tree(&tree)?;
        if let Some(hide) = hide {
            let shown: BTreeMap<OsString, TreeEntry> = entries
                .iter()
                .filter(|(p, _)| !hide(p))
                .map(|(p, e)| (p.clone(), e.clone()))
                .collect();
            if shown.len() != entries.len() {
                tree = self.write_tree(&shown)?;
                entries = shown;
            }
        }
        let expected: BTreeMap<OsString, String> = entries
            .iter()
            .filter(|(_, e)| e.kind == "blob" && e.mode != SYMLINK_MODE)
            .map(|(p, e)| (p.clone(), e.oid.clone()))
            .collect();
        let is_attr: BTreeSet<&OsString> = entries
            .keys()
            .filter(|p| p.as_bytes().rsplit(|b| *b == b'/').next() == Some(b".gitattributes"))
            .collect();
        let mut archived = tree;
        if !is_attr.is_empty() {
            let rest: BTreeMap<OsString, TreeEntry> = entries
                .iter()
                .filter(|(p, _)| !is_attr.contains(p))
                .map(|(p, e)| (p.clone(), e.clone()))
                .collect();
            archived = self.write_tree(&rest)?;
        }
        let root = absolute(dest);
        let checked: BTreeMap<OsString, String> = expected
            .iter()
            .filter(|(p, _)| !is_attr.contains(p))
            .map(|(p, o)| (p.clone(), o.clone()))
            .collect();
        let format = self.object_format()?;
        let result = self.git.stream(
            &["archive", "--format=tar", &archived],
            &Stream {
                git_dir: Some(&self.path),
                timeout: Some(SLOW_TIMEOUT),
                ..Stream::default()
            },
            None,
            |pipe| safe_extract_tar(pipe.stdout(), &root, Some(&checked), format),
        )?;
        let mut written = result.files;
        let attr_files: Vec<&OsString> = is_attr
            .iter()
            .copied()
            .filter(|p| expected.contains_key(*p))
            .collect();
        if !attr_files.is_empty() {
            let mut writer = DirWriter::new(&root, 0o755)?;
            self.cat_file(false, |cat| {
                for p in &attr_files {
                    let mut out = writer.create(&tree_parts(p.as_bytes())?, 0o644)?;
                    out.write_all(&cat.read(&expected[*p])?)?;
                    written.push((*p).clone());
                }
                Ok(())
            })?;
        }
        let have: BTreeSet<&OsString> = written.iter().collect();
        let missing: Vec<&OsString> = expected.keys().filter(|p| !have.contains(p)).collect();
        if let Some(first) = missing.first() {
            return Err(SnapshotError(format!(
                "archive is missing {} file(s), e.g. {}",
                missing.len(),
                crate::pystr::py_repr(&shown(first.as_bytes()))
            ))
            .into());
        }
        let skipped: BTreeSet<OsString> = entries
            .iter()
            .filter(|(_, e)| e.mode == SYMLINK_MODE)
            .map(|(p, _)| p.clone())
            .chain(result.skipped)
            .collect();
        Ok(SnapshotResult {
            files: written,
            skipped: skipped.into_iter().collect(),
        })
    }
}

/// `bytes.splitlines()`: lines end at `\n`, `\r` or `\r\n`.
fn byte_lines(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < data.len() {
        match data[i] {
            b'\n' => {
                out.push(&data[start..i]);
                start = i + 1;
            }
            b'\r' => {
                out.push(&data[start..i]);
                if data.get(i + 1) == Some(&b'\n') {
                    i += 1;
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < data.len() {
        out.push(&data[start..]);
    }
    out
}
