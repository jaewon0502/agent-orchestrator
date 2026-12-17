//! Paths every adapter keeps from or opens to its CLI (Python reference
//! `src/orch/adapters/base.py`, DESIGN.md §6, §7.2, §9.3).

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use crate::launch::Capability;

/// Credential files and dirs under the manager's own home that the adapters deny to the
/// file tools and the sandbox (P1a-DEFAULT, §6, §7.2).
pub const SECRET_HOME_PATHS: &[&str] = &[
    ".ssh",
    ".aws",
    ".config/gh",
    ".config/gcloud",
    ".config/git/credentials",
    ".git-credentials",
    ".netrc",
    ".docker",
    ".gnupg",
    ".kube",
    ".azure",
    ".npmrc",
    ".pypirc",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".codex",
    ".gemini",
    ".claude",
    ".claude.json",
    ".cache/huggingface/token",
    ".huggingface/token",
    ".config/op",
    ".config/.wrangler",
    ".wrangler",
    ".terraform.d/credentials.tfrc.json",
    ".vault-token",
    ".config/hub",
    ".config/glab-cli",
    ".oci",
    ".config/github-copilot",
    ".config/doctl",
    ".m2/settings.xml",
    ".m2/settings-security.xml",
    ".gradle/gradle.properties",
    ".yarnrc.yml",
    ".local/share/uv/credentials",
    ".zsh_history",
    ".bash_history",
    ".python_history",
    ".node_repl_history",
    ".psql_history",
    ".mysql_history",
];

/// Tool install trees under the person's home that R1's sandboxed commands may still read once
/// the home itself is denied (P1a-DEFAULT).
pub const TOOLCHAIN_HOME_PATHS: &[&str] = &[
    ".local/bin",
    ".local/share/uv/python",
    ".local/share/uv/tools",
    ".local/pipx",
    ".local/share/pipx",
    ".local/share/mise/installs",
    ".pyenv/versions",
    ".nvm/versions",
    ".volta/tools",
    ".bun/bin",
    ".deno/bin",
    ".cargo/bin",
    ".rustup/toolchains",
    "go/bin",
    "sdk",
];

/// True when the tree path `path` ("a/b/c") is, or lies under, a workspace rule file or
/// folder of `cap` (`Capability::workspace_rule_names`). Names compare case-insensitively
/// (lower case; the reference uses `casefold`, which differs only outside ASCII names).
pub fn is_workspace_rule_path(cap: &Capability, path: &str) -> bool {
    let parts: Vec<String> = path
        .split('/')
        .filter(|p| !p.is_empty())
        .map(str::to_lowercase)
        .collect();
    let Some(first) = parts.first() else {
        return false;
    };
    if cap
        .workspace_rule_root_names
        .iter()
        .any(|n| n.to_lowercase() == *first)
    {
        return true;
    }
    parts.iter().any(|p| {
        cap.workspace_rule_names
            .iter()
            .any(|n| n.to_lowercase() == *p)
    })
}

/// Python `os.path.abspath`: absolute and lexically normalized, symlinks left alone.
pub fn abspath(p: &Path) -> PathBuf {
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(p)
    };
    let mut out = PathBuf::from("/");
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(n) => out.push(n),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

/// Python `os.path.realpath` (not strict, 3.13 and later): every link on the path resolved,
/// also one whose target does not exist yet, and the missing rest kept as given. A link loop
/// stays as the link. Not `canonicalize`, which stops at the first missing part and so keeps a
/// dangling link instead of its target.
pub fn realpath(p: &Path) -> PathBuf {
    enum Step {
        Name(OsString),
        Up,
        /// The link at this path is resolved once the steps pushed after it are done.
        Resolved(PathBuf),
    }
    fn steps(p: &Path) -> impl DoubleEndedIterator<Item = Step> + '_ {
        p.components().filter_map(|c| match c {
            Component::Normal(n) => Some(Step::Name(n.to_os_string())),
            Component::ParentDir => Some(Step::Up),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => None,
        })
    }
    let mut path = if p.is_absolute() {
        PathBuf::from("/")
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
    };
    let mut rest: Vec<Step> = steps(p).rev().collect();
    // Link path -> its resolved target; None while it is being resolved, so a loop shows.
    let mut seen: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    while let Some(step) = rest.pop() {
        let name = match step {
            Step::Resolved(link) => {
                seen.insert(link, Some(path.clone()));
                continue;
            }
            Step::Up => {
                path.pop();
                continue;
            }
            Step::Name(name) => name,
        };
        let next = path.join(&name);
        let is_link = std::fs::symlink_metadata(&next).is_ok_and(|m| m.file_type().is_symlink());
        if !is_link {
            path = next;
            continue;
        }
        match seen.get(&next) {
            Some(Some(done)) => {
                path = done.clone();
                continue;
            }
            Some(None) => {
                path = next;
                continue;
            }
            None => {}
        }
        let Ok(target) = std::fs::read_link(&next) else {
            path = next;
            continue;
        };
        if target.is_absolute() {
            path = PathBuf::from("/");
        }
        seen.insert(next.clone(), None);
        rest.push(Step::Resolved(next));
        rest.extend(steps(&target).rev());
    }
    path
}

/// Absolute credential paths for the adapters' secret path lists. `skip`: entries of
/// `SECRET_HOME_PATHS` an adapter needs itself; `extra`: more paths. A path that is a symlink
/// adds its target too, also a target that does not exist yet. Missing paths stay listed: they
/// may appear later.
pub fn home_secret_paths(home: &Path, skip: &[&str], extra: &[PathBuf]) -> Vec<PathBuf> {
    let base = abspath(home);
    let mut out: Vec<PathBuf> = Vec::new();
    let cands = SECRET_HOME_PATHS
        .iter()
        .filter(|rel| !skip.contains(rel))
        .map(|rel| base.join(rel))
        .chain(extra.iter().cloned());
    for p in cands {
        for q in [abspath(&p), realpath(&p)] {
            if !out.contains(&q) {
                out.push(q);
            }
        }
    }
    out
}

/// True when `child` is `parent` or below it, literally or after resolving links.
fn holds(parent: &Path, child: &Path) -> bool {
    child.starts_with(parent) || realpath(child).starts_with(realpath(parent))
}

/// Existing tool dirs under `home` to re-open for reading inside a home-wide deny: the
/// `TOOLCHAIN_HOME_PATHS` entries and the absolute `path_env` (PATH) entries below `home`. A
/// candidate that is the home itself, or that holds or lies in a `denied` path, is left out.
pub fn home_toolchain_paths(home: &Path, path_env: &str, denied: &[PathBuf]) -> Vec<PathBuf> {
    let base = abspath(home);
    let denied: Vec<PathBuf> = denied.iter().map(|d| abspath(d)).collect();
    let cands = TOOLCHAIN_HOME_PATHS.iter().map(|rel| base.join(rel)).chain(
        path_env
            .split(':')
            .filter(|e| !e.is_empty() && Path::new(e).is_absolute())
            .map(PathBuf::from),
    );
    let mut out: Vec<PathBuf> = Vec::new();
    for c in cands.map(|c| abspath(&c)) {
        if out.contains(&c) || !holds(&base, &c) || holds(&c, &base) || !c.is_dir() {
            continue;
        }
        if denied.iter().any(|d| holds(d, &c) || holds(&c, d)) {
            continue;
        }
        out.push(c);
    }
    out
}
