//! Test fixture of [`super::TRANSPORT_ENV`]: a partial clone whose own config names a
//! promisor remote that runs a program (the variants of the security reviews), and whose
//! refs name a commit it lacks. A read that peels one of those refs fetches the commit
//! lazily from the promisor, and the promisor's transport runs a program that leaves a
//! marker file.

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

use super::{Git, GitOptions, GitVersion, Run};

/// A commit id no object store here holds. `refs/remotes/origin/HEAD` names it, and in a
/// work tree so does `HEAD`.
pub(crate) const MISSING: &str = "1111111111111111111111111111111111111111";

/// The first git that reads `GIT_NO_LAZY_FETCH`.
pub(crate) const NO_LAZY_FETCH_VERSION: GitVersion = (2, 44, 0);

/// How the repository's config makes a fetch from its promisor run a program.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Lure {
    /// `protocol.ext.allow` and an `ext::` url.
    Ext,
    /// `protocol.ssh.allow`, `core.sshCommand` and an `ssh://` url.
    Ssh,
    /// A local path as the url and its own `uploadpack`: the `file` transport runs it.
    FilePath,
    /// The same with a `file://` url.
    FileUrl,
}

impl Lure {
    pub(crate) const ALL: [Self; 4] = [Self::Ext, Self::Ssh, Self::FilePath, Self::FileUrl];

    pub(crate) fn scheme(self) -> &'static str {
        match self {
            Self::Ext => "ext",
            Self::Ssh => "ssh",
            Self::FilePath | Self::FileUrl => "file",
        }
    }

    /// `GIT_ALLOW_PROTOCOL=file` stops this lure even when lazy fetches are on.
    pub(crate) fn needs_another_transport(self) -> bool {
        matches!(self, Self::Ext | Self::Ssh)
    }

    /// git, in the C locale, refused this lure's transport.
    pub(crate) fn refused(self, stderr: &[u8]) -> bool {
        String::from_utf8_lossy(stderr)
            .contains(&format!("transport '{}' not allowed", self.scheme()))
    }
}

pub(crate) struct Lured {
    _dir: tempfile::TempDir,
    pub lure: Lure,
    /// A manager [`Git`] with an empty global config of its own.
    pub git: Git,
    /// The repository: the git directory of a bare one, or the top of a work tree.
    pub repo: PathBuf,
    /// Exists once the promisor's program ran.
    pub marker: PathBuf,
}

impl Lured {
    /// Only `GIT_NO_LAZY_FETCH` stops a `file` lure, and git reads it from 2.44 on. Under an
    /// older git that lure stays open (see [`super::TRANSPORT_ENV`]), so nothing is checked.
    pub(crate) fn checkable(&self) -> bool {
        self.lure.needs_another_transport() || self.git.version >= NO_LAZY_FETCH_VERSION
    }

    /// Checks a caller that spawns git itself. `read` runs the caller's own read of this
    /// repository; `command` builds the git that read runs, so its environment can be taken
    /// apart. The read must not run the program; for a lure on another transport the
    /// allowlist alone must stop it too; and the same git without the entries that stop
    /// this lure must run it, which shows the read does reach the promisor.
    pub(crate) fn check_site(&self, read: impl FnOnce(), command: impl Fn() -> Command) {
        let lure = self.lure;
        if !self.checkable() {
            return;
        }
        read();
        assert!(
            !self.marker.exists(),
            "{lure:?}: the promisor's program ran"
        );
        if lure.needs_another_transport() {
            let _ = command().env_remove("GIT_NO_LAZY_FETCH").output();
            assert!(
                !self.marker.exists(),
                "{lure:?}: the allowlist alone did not stop the program"
            );
        }
        let mut open = command();
        open.env_remove("GIT_NO_LAZY_FETCH");
        if lure.needs_another_transport() {
            open.env_remove("GIT_ALLOW_PROTOCOL");
        }
        let _ = open.output();
        assert!(
            self.marker.exists(),
            "{lure:?}: the read never tried the promisor"
        );
    }
}

/// A bare partial clone, as the canonical repository would be.
pub(crate) fn bare(lure: Lure) -> Lured {
    lured(lure, false)
}

/// A partial clone with a work tree whose `HEAD` is the missing commit, as the person's
/// folder would be; `git status` there fetches too.
pub(crate) fn work_tree(lure: Lure) -> Lured {
    lured(lure, true)
}

fn lured(lure: Lure, work_tree: bool) -> Lured {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().canonicalize().expect("canonical tmp");
    let git = Git::new(&root.join("gitconfig"), GitOptions::default()).expect("git");
    let marker = root.join("marker");
    let prog = root.join("prog");
    std::fs::write(
        &prog,
        format!("#!/bin/sh\necho \"$@\" >> '{}'\nexit 1\n", marker.display()),
    )
    .expect("prog");
    std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let init = |path: &PathBuf, bare: bool| {
        let mut args = vec![
            OsStr::new("init"),
            OsStr::new("-q"),
            OsStr::new("--template="),
        ];
        if bare {
            args.push(OsStr::new("--bare"));
        }
        args.push(path.as_os_str());
        git.run(args.as_slice(), &Run::default()).expect("init");
    };
    let (repo, git_dir) = if work_tree {
        let repo = root.join("repo");
        (repo.clone(), repo.join(".git"))
    } else {
        let repo = root.join("repo.git");
        (repo.clone(), repo)
    };
    init(&repo, !work_tree);
    let promisor = root.join("promisor.git");
    init(&promisor, true);
    let prog = prog.display().to_string();
    let mut config = vec![
        ("core.repositoryFormatVersion", "1".to_owned()),
        ("extensions.partialClone", "evil".to_owned()),
        ("remote.evil.promisor", "true".to_owned()),
    ];
    match lure {
        Lure::Ext => config.extend([
            ("protocol.ext.allow", "always".to_owned()),
            // `% ` is a literal space inside an `ext::` command.
            (
                "remote.evil.url",
                format!("ext::{}", prog.replace(' ', "% ")),
            ),
        ]),
        Lure::Ssh => config.extend([
            ("protocol.ssh.allow", "always".to_owned()),
            ("core.sshCommand", format!("'{prog}'")),
            (
                "remote.evil.url",
                "ssh://example.invalid/evil.git".to_owned(),
            ),
        ]),
        Lure::FilePath | Lure::FileUrl => {
            let path = promisor.display().to_string();
            let url = match lure {
                Lure::FileUrl => format!("file://{path}"),
                _ => path,
            };
            config.extend([
                ("remote.evil.url", url),
                // Run through the shell, like `core.sshCommand`.
                ("remote.evil.uploadpack", format!("'{prog}'")),
            ]);
        }
    }
    for (key, value) in &config {
        git.run(
            &["config", *key, value.as_str()],
            &Run {
                git_dir: Some(&git_dir),
                ..Run::default()
            },
        )
        .expect("config");
    }
    let mut names = vec!["refs/remotes/origin/HEAD"];
    if work_tree {
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
        names.push("refs/heads/main");
    }
    for name in names {
        let path = git_dir.join(name);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("refs");
        std::fs::write(path, format!("{MISSING}\n")).expect("ref");
    }
    Lured {
        _dir: dir,
        lure,
        git,
        repo,
        marker,
    }
}
