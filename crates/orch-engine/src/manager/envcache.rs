//! The packages of a project (DESIGN.md §24.2): one environment per lock file, outside the
//! repository, made once and then read by the checks and the workers. An approved change of
//! the packages is a new lock file, and so a new environment.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use orch_contract::{Ecosystem, PackageChange};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::local::{Problem, TAIL, execute};
use super::worker_status::MissingDependency;
use crate::cards::norm_glob;
use crate::loopback::Stubs;
use crate::protected::{glob_match, glob_takes_in};
use crate::stacks::{Stack, Tools, toolchain_env};
use crate::state::StatePaths;

/// Part of every key: environments of another way to make them are not used.
const BUILDER: &str = "2";
/// Lets a project with a `src` folder import its own packages, which are not installed, from
/// the copy a command runs in. They come last, as with an editable installation.
const OWN_CODE: &str =
    "import os, sys; sys.path += filter(os.path.isdir, [os.path.abspath('src')])\n";
const INSTALL_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// How long a failed installation is not tried again.
const FAILED_REST: Duration = Duration::from_secs(10 * 60);
const MANIFEST_MAX: u64 = 32 * 1024 * 1024;
/// What cargo may say about the members of a workspace.
const METADATA_MAX: usize = 32 * 1024 * 1024;
/// Entries of a folder looked at for the manifests of its workspace packages.
const WALK_MAX: usize = 20_000;
/// What an installation sees of the manager's environment: its programs, the person's own
/// package settings under HOME, and the way out to the network. No credential (§24.2).
const PASSED: [&str; 16] = [
    "PATH",
    "HOME",
    "USER",
    "LANG",
    "LC_ALL",
    "TMPDIR",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "https_proxy",
    "http_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

/// The package manager that reads a lock file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Installer {
    Uv,
    Pip,
    Npm,
    Pnpm,
    Go,
    Cargo,
}

impl Installer {
    /// Of two for one language the first is used, as in [`Self::keeps`].
    const ALL: [Self; 6] = [
        Self::Uv,
        Self::Pip,
        Self::Pnpm,
        Self::Npm,
        Self::Go,
        Self::Cargo,
    ];

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Uv => "uv",
            Self::Pip => "pip",
            Self::Npm => "npm",
            Self::Pnpm => "pnpm",
            Self::Go => "go",
            Self::Cargo => "cargo",
        }
    }

    /// The file that says which packages, at the top of the repository.
    pub fn lock(self) -> &'static str {
        match self {
            Self::Uv => "uv.lock",
            Self::Pip => "requirements.txt",
            Self::Npm => "package-lock.json",
            Self::Pnpm => "pnpm-lock.yaml",
            Self::Go => "go.sum",
            Self::Cargo => "Cargo.lock",
        }
    }

    /// What a change of the packages can rewrite, at the top of the repository.
    fn files(self) -> [&'static str; 2] {
        let manifest = match self {
            Self::Uv => "pyproject.toml",
            Self::Pip => return ["requirements.txt"; 2],
            Self::Npm | Self::Pnpm => "package.json",
            Self::Go => "go.mod",
            Self::Cargo => "Cargo.toml",
        };
        [manifest, self.lock()]
    }

    /// The package manager that the project in `folder` keeps its packages of `ecosystem` with.
    pub(super) fn keeps(ecosystem: Ecosystem, folder: &Path) -> Option<Self> {
        let has = |name: &str| folder.join(name).is_file();
        match ecosystem {
            Ecosystem::Pypi if has(Self::Uv.lock()) => Some(Self::Uv),
            Ecosystem::Pypi if has(Self::Pip.lock()) => Some(Self::Pip),
            Ecosystem::Pypi => {
                let project = read_file(&folder.join("pyproject.toml"))
                    .is_some_and(|text| contains(&text, b"[project]"));
                Some(if project { Self::Uv } else { Self::Pip })
            }
            Ecosystem::Npm if has(Self::Pnpm.lock()) => Some(Self::Pnpm),
            Ecosystem::Npm => (has("package.json")
                && !["yarn.lock", "bun.lock", "bun.lockb"].into_iter().any(has))
            .then_some(Self::Npm),
            Ecosystem::Go => has("go.mod").then_some(Self::Go),
            Ecosystem::Crates => has("Cargo.toml").then_some(Self::Cargo),
            _ => None,
        }
    }

    pub(super) fn serves(self, stack: Stack) -> bool {
        matches!(
            (self, stack),
            (Self::Uv | Self::Pip, Stack::Pytest)
                | (Self::Npm | Self::Pnpm, Stack::Vitest | Stack::Jest)
                | (Self::Go, Stack::Go)
                | (Self::Cargo, Stack::Cargo)
        )
    }

    /// The programs whose version decides what an installation gives.
    fn programs(self) -> &'static [&'static str] {
        match self {
            Self::Uv => &["uv"],
            Self::Pip => &[],
            Self::Npm => &["node", "npm"],
            Self::Pnpm => &["node", "pnpm"],
            Self::Go => &["go"],
            Self::Cargo => &["cargo"],
        }
    }
}

/// What an environment is made from: the lock file and the manifests it goes with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recipe {
    installer: Installer,
    files: BTreeMap<String, Vec<u8>>,
}

impl Recipe {
    /// What the checks of `stack` need installed for the project in `folder`. `None` without a
    /// lock file, or with one that names no package.
    #[must_use]
    pub fn read(stack: Stack, folder: &Path) -> Option<Self> {
        let mut found = Self::all(folder);
        found.retain(|r| r.installer.serves(stack));
        found.into_iter().next()
    }

    /// Every environment of `folder`. A repository can hold two languages.
    #[must_use]
    pub fn all(folder: &Path) -> Vec<Self> {
        let mut found: Vec<Self> = Vec::new();
        for installer in Installer::ALL {
            let Some(recipe) = Self::of(installer, folder) else {
                continue;
            };
            // uv.lock before an exported requirements.txt, and so on.
            let taken = Stack::ALL
                .iter()
                .any(|s| installer.serves(*s) && found.iter().any(|r| r.installer.serves(*s)));
            if !taken {
                found.push(recipe);
            }
        }
        found
    }

    fn of(installer: Installer, folder: &Path) -> Option<Self> {
        let lock = read_file(&folder.join(installer.lock()))?;
        if installer == Installer::Cargo && !contains(&lock, b"\nsource = ") {
            return None;
        }
        let mut names: Vec<String> = match installer {
            Installer::Uv => vec!["pyproject.toml".to_owned()],
            Installer::Pip => requirement_files(folder)?,
            Installer::Npm | Installer::Pnpm => {
                let mut names = package_manifests(folder);
                names.extend([".npmrc".to_owned(), "pnpm-workspace.yaml".to_owned()]);
                names
            }
            Installer::Go => vec!["go.mod".to_owned()],
            Installer::Cargo => vec![".cargo/config.toml".to_owned()],
        };
        names.sort_unstable();
        let mut files: BTreeMap<String, Vec<u8>> = names
            .into_iter()
            .filter_map(|n| Some((n.clone(), read_file(&folder.join(n))?)))
            .collect();
        files.insert(installer.lock().to_owned(), lock);
        Some(Self { installer, files })
    }

    #[must_use]
    pub fn installer(&self) -> Installer {
        self.installer
    }

    fn digest(&self) -> String {
        self.digest_of(BUILDER)
    }

    fn digest_of(&self, builder: &str) -> String {
        let mut hash = Sha256::new();
        for part in [builder.as_bytes(), self.installer.name().as_bytes()]
            .into_iter()
            .chain(self.files.iter().flat_map(|(n, d)| [n.as_bytes(), &d[..]]))
        {
            hash.update((part.len() as u64).to_le_bytes());
            hash.update(part);
        }
        crate::hex::encode(&hash.finalize())
    }
}

/// A plain file of the project, not a link out of it.
fn read_file(path: &Path) -> Option<Vec<u8>> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > MANIFEST_MAX {
        return None;
    }
    let mut data = Vec::new();
    File::open(path)
        .ok()?
        .take(MANIFEST_MAX)
        .read_to_end(&mut data)
        .ok()?;
    Some(data)
}

fn contains(data: &[u8], text: &[u8]) -> bool {
    data.windows(text.len()).any(|w| w == text)
}

/// The `requirements*.txt` of the project and the files they name. `None` when one of them
/// installs a folder of the project: such an environment holds code that a check is about.
fn requirement_files(folder: &Path) -> Option<Vec<String>> {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    let names: Vec<String> = entries
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    let read = |name: &str| read_file(&folder.join(name));
    requirement_names(names.iter().map(String::as_str), &read)
}

/// [`requirement_files`] of a project with the files `top` in its first folder, which `read`
/// reads by their path.
pub(super) fn requirement_names<'a>(
    top: impl Iterator<Item = &'a str>,
    read: &dyn Fn(&str) -> Option<Vec<u8>>,
) -> Option<Vec<String>> {
    let mut left: Vec<String> = top
        .filter(|n| n.starts_with("requirements") && n.ends_with(".txt") && !n.contains('/'))
        .map(str::to_owned)
        .collect();
    let mut found = Vec::new();
    while let Some(name) = left.pop() {
        let Some(data) = read(&name).filter(|_| !found.contains(&name)) else {
            continue;
        };
        for line in String::from_utf8_lossy(&data).lines() {
            let line = line.split(" #").next().unwrap_or_default().trim();
            let option = |names: [&str; 2]| {
                let value = names.iter().find_map(|n| line.strip_prefix(n))?;
                Some(value.trim_start_matches([' ', '=']))
            };
            let named = option(["--requirement", "-r"]).or_else(|| option(["--constraint", "-c"]));
            if let Some(named) = named {
                left.push(beside(&name, named)?);
            }
            let folder = option(["--editable", "-e"]).is_some_and(|what| !what.contains("://"));
            if folder || line.starts_with('.') || line.starts_with("file:.") {
                return None;
            }
        }
        found.push(name);
    }
    Some(found)
}

/// The path `named` in the file `name`, from the top of the project. `None` outside of it.
fn beside(name: &str, named: &str) -> Option<String> {
    let mut parts: Vec<&str> = name.split('/').collect();
    parts.pop();
    for part in named.split('/') {
        match part {
            "." => {}
            ".." => drop(parts.pop()?),
            "" => return None,
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// `package.json` of the project and of the packages of its workspace.
fn package_manifests(folder: &Path) -> Vec<String> {
    let (mut found, mut left) = (Vec::new(), WALK_MAX);
    let mut dirs = vec![String::new()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(folder.join(&dir))
            .into_iter()
            .flatten()
            .flatten()
        {
            if left == 0 {
                return found;
            }
            left -= 1;
            let (Ok(kind), Ok(name)) = (entry.file_type(), entry.file_name().into_string()) else {
                continue;
            };
            let path = if dir.is_empty() {
                name.clone()
            } else {
                format!("{dir}/{name}")
            };
            if kind.is_dir() && name != "node_modules" && !name.starts_with('.') {
                dirs.push(path);
            } else if kind.is_file() && name == "package.json" {
                found.push(path);
            }
        }
    }
    found
}

/// What makes an environment: the manager's Python, and where the other programs are.
#[derive(Clone, Copy)]
pub struct Base<'a> {
    pub python: &'a Path,
    /// Changes with that Python's version and packages.
    pub identity: &'a str,
    pub tools: &'a Tools,
}

/// An installed environment. Its files are read-only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Environment {
    installer: Installer,
    dir: PathBuf,
    /// The folders of the project that hold a `package.json`.
    packages: Vec<String>,
}

impl Environment {
    /// The interpreter that sees the packages.
    #[must_use]
    pub fn python(&self) -> Option<PathBuf> {
        matches!(self.installer, Installer::Uv | Installer::Pip)
            .then(|| self.dir.join("venv/bin/python"))
    }

    /// The folder of programs to look in first.
    #[must_use]
    pub fn programs(&self) -> Option<PathBuf> {
        self.python().and_then(|p| Some(p.parent()?.to_owned()))
    }

    /// What tells the tools where the packages are, and that they fetch no other.
    #[must_use]
    pub fn vars(&self) -> Vec<(&'static str, OsString)> {
        match self.installer {
            Installer::Uv | Installer::Pip => vec![("VIRTUAL_ENV", self.dir.join("venv").into())],
            Installer::Npm | Installer::Pnpm => Vec::new(),
            Installer::Go => vec![
                ("GOMODCACHE", self.dir.join("mod").into()),
                ("GOPROXY", "off".into()),
            ],
            Installer::Cargo => vec![
                ("CARGO_HOME", self.dir.join("cargo").into()),
                ("CARGO_NET_OFFLINE", "true".into()),
            ],
        }
    }

    /// Whether [`Self::attach`] puts `node_modules` into the project.
    #[must_use]
    pub fn links(&self) -> bool {
        matches!(self.installer, Installer::Npm | Installer::Pnpm)
    }

    /// Give a copy of the project its `node_modules`. The folder is the copy's own, as the
    /// test runners keep their caches in it; the packages in it are links.
    ///
    /// # Errors
    /// When a link cannot be made.
    pub fn attach(&self, work: &Path) -> io::Result<()> {
        if !self.links() {
            return Ok(());
        }
        for package in &self.packages {
            let from = self.dir.join("project").join(package).join("node_modules");
            let to = work.join(package).join("node_modules");
            if from.is_dir() && !to.exists() && work.join(package).is_dir() {
                link_packages(&from, &to)?;
            }
        }
        Ok(())
    }
}

fn link_packages(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (name, kind) = (entry.file_name(), entry.file_type()?);
        let at = to.join(&name);
        if kind.is_symlink() {
            // A package of the workspace: the link leads to its folder in the copy.
            symlink(fs::read_link(entry.path())?, at)?;
        } else if kind.is_dir() && name.as_encoded_bytes().starts_with(b"@") {
            link_packages(&entry.path(), &at)?;
        } else {
            symlink(entry.path(), at)?;
        }
    }
    Ok(())
}

/// What the commands run in a copy of a project find there (§24.2): its installed packages, of
/// every language it has, and the stand-ins of the services it calls.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Project {
    packages: Vec<Environment>,
    addresses: Vec<(String, String)>,
}

impl Project {
    /// See [`Environment::attach`].
    ///
    /// # Errors
    /// When a link cannot be made.
    pub fn attach(&self, work: &Path) -> io::Result<()> {
        self.packages.iter().try_for_each(|e| e.attach(work))
    }

    #[must_use]
    pub fn links(&self) -> bool {
        self.packages.iter().any(Environment::links)
    }

    /// With the address variables of `stubs`, which end when it does.
    #[must_use]
    pub fn with_stubs(mut self, stubs: &Stubs) -> Self {
        self.addresses = stubs.vars().to_vec();
        self
    }

    /// The variables of a command that would search `path`.
    #[must_use]
    pub fn vars(&self, path: &OsStr) -> Vec<(String, OsString)> {
        let programs = self.packages.iter().filter_map(Environment::programs);
        let search = std::env::join_paths(programs.chain(std::env::split_paths(path)));
        let of_packages = self.packages.iter().flat_map(Environment::vars);
        let addresses = self.addresses.iter().cloned();
        let mut vars: Vec<_> = of_packages
            .map(|(name, value)| (name.to_owned(), value))
            .chain(addresses.map(|(name, value)| (name, value.into())))
            .collect();
        let search = search.unwrap_or_else(|_| path.to_owned());
        vars.push(("PATH".to_owned(), search));
        vars
    }

    /// The program of a command: the project's own Python in the place of the manager's.
    #[must_use]
    pub fn program(&self, program: &str) -> PathBuf {
        let name = Path::new(program).file_name().and_then(OsStr::to_str);
        let version = |n: &str| n.chars().all(|c| c.is_ascii_digit() || c == '.');
        name.filter(|n| n.strip_prefix("python").is_some_and(version))
            .and_then(|_| self.packages.iter().find_map(Environment::python))
            .unwrap_or_else(|| program.into())
    }
}

impl From<Option<Environment>> for Project {
    fn from(one: Option<Environment>) -> Self {
        Self {
            packages: one.into_iter().collect(),
            addresses: Vec::new(),
        }
    }
}

/// Why there is no environment.
#[derive(Debug, PartialEq, Eq)]
pub struct Failure {
    /// The end of what the installer said, or nothing when it could not run.
    pub log: Vec<String>,
}

/// The folder of all environments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cache {
    root: PathBuf,
}

impl Cache {
    #[must_use]
    pub fn of(paths: &StatePaths) -> Self {
        Self {
            root: paths.cache().join("envs"),
        }
    }

    fn environment(&self, recipe: &Recipe, dir: PathBuf) -> Environment {
        let packages = recipe.files.keys().filter_map(|n| {
            let dir = n.strip_suffix("package.json")?;
            Some(dir.trim_end_matches('/').to_owned())
        });
        Environment {
            installer: recipe.installer,
            dir,
            packages: packages.collect(),
        }
    }

    /// The environment last made for `recipe`, for a reader that makes none itself.
    #[must_use]
    pub fn known(&self, recipe: &Recipe) -> Option<Environment> {
        // Under the root as it was given, as `get` returns it: the root may be behind a link.
        let key = fs::read_link(self.root.join(self.last(recipe))).ok()?;
        let dir = self.root.join(key);
        dir.join("ready")
            .is_file()
            .then(|| self.environment(recipe, dir))
    }

    /// Let an installation that failed shortly before be tried again: a person asked for it.
    pub fn forget_failures(&self) {
        for entry in fs::read_dir(&self.root).into_iter().flatten().flatten() {
            let _ = fs::remove_file(entry.path().join("failed"));
        }
    }

    /// What was installed for the project in `folder`.
    #[must_use]
    pub fn project(&self, folder: &Path) -> Project {
        let recipes = Recipe::all(folder);
        Project {
            packages: recipes.iter().filter_map(|r| self.known(r)).collect(),
            addresses: Vec::new(),
        }
    }

    fn last(&self, recipe: &Recipe) -> String {
        format!("last-{}", recipe.digest())
    }

    /// The environment of `recipe`, installed now when there is none. `folder` is a copy of
    /// the project, which an installation leaves as it is.
    ///
    /// # Errors
    /// When the installation fails, or did shortly before.
    pub fn get(
        &self,
        recipe: &Recipe,
        folder: &Path,
        base: Base<'_>,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Environment, Failure> {
        let none = |_| Failure { log: Vec::new() };
        let key = self.key(recipe, base, stopped);
        let key = key.ok_or(Failure { log: Vec::new() })?;
        fs::create_dir_all(&self.root).map_err(none)?;
        let dir = self.root.join(&key);
        if !dir.join("ready").is_file() {
            let lock = File::create(self.root.join(format!("{key}.lock"))).map_err(none)?;
            // Another check may be installing the same packages.
            while lock.try_lock().is_err() {
                if stopped() {
                    return Err(Failure { log: Vec::new() });
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            if !dir.join("ready").is_file() {
                let rests = dir
                    .join("failed")
                    .metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|at| at.elapsed().is_ok_and(|age| age < FAILED_REST));
                if rests {
                    return Err(Failure { log: log(&dir) });
                }
                let made = Install {
                    recipe,
                    folder,
                    base,
                    dir: &dir,
                    stopped,
                }
                .run();
                if let Err(problem) = made {
                    if problem == Problem::Failed {
                        let _ = fs::write(dir.join("failed"), "");
                    }
                    return Err(Failure { log: log(&dir) });
                }
            }
        }
        let last = self.root.join(self.last(recipe));
        if fs::read_link(&last).ok().as_deref() != Some(Path::new(&key)) {
            // A new link takes the place of the old one in one step.
            let new = self.root.join(format!("{key}.link"));
            let _ = fs::remove_file(&new);
            symlink(&key, &new)
                .and_then(|()| fs::rename(&new, &last))
                .map_err(none)?;
        }
        Ok(self.environment(recipe, dir))
    }

    /// The lock file, the versions of what reads it, and this machine's kind.
    fn key(&self, recipe: &Recipe, base: Base<'_>, stopped: &dyn Fn() -> bool) -> Option<String> {
        let mut parts = vec![
            recipe.digest(),
            std::env::consts::OS.to_owned(),
            std::env::consts::ARCH.to_owned(),
        ];
        if recipe.installer.serves(Stack::Pytest) {
            parts.push(base.identity.to_owned());
        }
        for program in recipe.installer.programs() {
            parts.push(base.tools.version(program, stopped)?);
        }
        Some(crate::hex::sha256(parts.join("\n")))
    }
}

fn log(dir: &Path) -> Vec<String> {
    tail(&fs::read(dir.join("install.log")).unwrap_or_default())
}

fn tail(text: &[u8]) -> Vec<String> {
    let text = crate::redact::redact(&String::from_utf8_lossy(text)).to_string();
    let lines: Vec<_> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let from = lines.len().saturating_sub(8);
    lines[from..].iter().map(|l| (*l).to_owned()).collect()
}

/// A file of the project, by its path, with what is in it now.
pub(super) type Written = Vec<(String, Vec<u8>)>;

/// What came of a change of the packages.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Change {
    Made {
        installer: Installer,
        files: Written,
        /// The members of a Cargo workspace it was made in, by their names. Empty for a project
        /// whose top folder has the packages.
        members: Vec<String>,
    },
    /// None of the members of the workspace, which are these, is a place for it.
    NoPlace(Vec<String>),
}

/// Let the package manager of the project in `folder` make the change `asked` for, in its
/// manifest and its lock file. The files that differ now come back; nothing is installed. In a
/// Cargo workspace whose top is no package, the change is made in each member that has files in
/// the paths `within`.
///
/// # Errors
/// When no package manager here can, or it refuses.
pub(super) fn change(
    base: Base<'_>,
    folder: &Path,
    asked: &MissingDependency,
    within: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<Change, Failure> {
    let refused = |why: String| Failure { log: vec![why] };
    let ecosystem = asked.ecosystem.as_str();
    let installer = Installer::keeps(asked.ecosystem, folder)
        .ok_or_else(|| refused(format!("no known {ecosystem} manifest and lock file here")))?;
    let mut commands = steps(installer, folder, asked);
    let mut names = installer.files().map(str::to_owned).to_vec();
    let mut members = Vec::new();
    // `cargo update`, for a newer version alone, is about the whole workspace.
    if installer == Installer::Cargo
        && commands[0][0] != "update"
        && let Some(all) = workspace(base, folder, stopped)?
    {
        let Some(places) = places(&all, asked, within) else {
            return Ok(Change::NoPlace(all.into_iter().map(|m| m.name).collect()));
        };
        let each = places.iter().map(|place| place.command(asked));
        commands.splice(..1, each);
        members = places.iter().map(|p| p.member.name.clone()).collect();
        members.dedup();
        names.extend(all.iter().map(|m| format!("{}/Cargo.toml", m.folder)));
    }
    let read = || -> Vec<_> { names.iter().map(|n| read_file(&folder.join(n))).collect() };
    let before = read();
    if installer == Installer::Pip {
        let text = String::from_utf8_lossy(before[0].as_deref().unwrap_or_default()).into_owned();
        let now = requirements(&text, asked);
        if now != text
            && asked.change != PackageChange::Remove
            && requirement_files(folder).is_none()
        {
            // There is no environment for such a file, so nothing would install the package.
            return Err(refused(format!(
                "requirements.txt installs the project itself or names a file outside of it, so \
                 the packages are those of the Python that runs orch: install {0} there, add the \
                 line {0} to requirements.txt and try again",
                asked.spec()
            )));
        }
        fs::write(folder.join(installer.lock()), now).map_err(|_| Failure { log: Vec::new() })?;
    }
    let private = tempfile::tempdir().map_err(|_| Failure { log: Vec::new() })?;
    for args in commands {
        let name = installer.name();
        let program = base
            .tools
            .find(name)
            .ok_or_else(|| refused(format!("{name}: not found")))?;
        let mut cmd = command(&program, folder);
        cmd.args(args)
            .env("GOMODCACHE", private.path().join("mod"))
            .env("UV_PROJECT_ENVIRONMENT", private.path().join("venv"))
            .env("UV_PYTHON", base.python);
        let output = execute(cmd, INSTALL_TIMEOUT, TAIL, true, stopped)
            .map_err(|_| Failure { log: Vec::new() })?;
        if output.exit != 0 {
            return Err(Failure {
                log: tail(&output.stdout),
            });
        }
    }
    let after = names.iter().zip(read());
    let written: BTreeMap<_, _> = after
        .zip(before)
        .filter(|((_, now), old)| now != old)
        .filter_map(|((name, now), _)| Some((name.clone(), now?)))
        .collect();
    Ok(Change::Made {
        installer,
        files: written.into_iter().collect(),
        members,
    })
}

/// A package of a Cargo workspace, below its top folder.
struct Member {
    name: String,
    folder: String,
    dependencies: Vec<Dependency>,
}

/// A package that a member has, and which of its tables that is in.
struct Dependency {
    package: String,
    /// What the member calls it.
    key: String,
    table: Vec<String>,
}

/// The members of the Cargo workspace in `folder`, as cargo tells them. `None` when the top
/// folder is a package, which cargo then changes by itself, or no workspace.
fn workspace(
    base: Base<'_>,
    folder: &Path,
    stopped: &dyn Fn() -> bool,
) -> Result<Option<Vec<Member>>, Failure> {
    let top = read_file(&folder.join("Cargo.toml")).and_then(|t| String::from_utf8(t).ok());
    let top = top.and_then(|text| text.parse::<toml::Table>().ok());
    if top.is_none_or(|top| top.contains_key("package") || !top.contains_key("workspace")) {
        return Ok(None);
    }
    let failed = |log| Failure { log };
    let program =
        (base.tools.find("cargo")).ok_or_else(|| failed(vec!["cargo: not found".to_owned()]))?;
    let ask = |limit, merged| {
        let mut cmd = command(&program, folder);
        cmd.args(["metadata", "--no-deps", "--format-version", "1"]);
        execute(cmd, INSTALL_TIMEOUT, limit, merged, stopped).map_err(|_| failed(Vec::new()))
    };
    let told = ask(METADATA_MAX, false)?;
    if told.exit != 0 {
        // Again, for what it says about the reason.
        return Err(failed(tail(&ask(TAIL, true)?.stdout)));
    }
    let unread = || {
        failed(vec![
            "cargo metadata: an answer that cannot be read".to_owned(),
        ])
    };
    let told: Value = serde_json::from_slice(&told.stdout).map_err(|_| unread())?;
    let root = Path::new(told["workspace_root"].as_str().ok_or_else(unread)?);
    let packages = told["packages"].as_array().ok_or_else(unread)?;
    Ok(Some(
        packages.iter().filter_map(|p| member(p, root)).collect(),
    ))
}

/// One package of `cargo metadata`, unless its folder is outside of `root`.
fn member(package: &Value, root: &Path) -> Option<Member> {
    let manifest = Path::new(package["manifest_path"].as_str()?);
    let dependency = |d: &Value| {
        let package = d["name"].as_str()?.to_owned();
        let mut table = match d["kind"].as_str() {
            Some(kind) => vec![format!("--{kind}")],
            None => Vec::new(),
        };
        if let Some(target) = d["target"].as_str() {
            table.extend(["--target".to_owned(), target.to_owned()]);
        }
        Some(Dependency {
            key: d["rename"].as_str().unwrap_or(&package).to_owned(),
            package,
            table,
        })
    };
    Some(Member {
        name: package["name"].as_str()?.to_owned(),
        folder: manifest
            .parent()?
            .strip_prefix(root)
            .ok()?
            .to_str()?
            .to_owned(),
        dependencies: (package["dependencies"].as_array()?.iter())
            .filter_map(dependency)
            .collect(),
    })
}

/// Where in a workspace a change is made.
struct Place<'a> {
    member: &'a Member,
    /// The dependency that goes or gets other versions.
    old: Option<&'a Dependency>,
}

impl Place<'_> {
    fn command(&self, asked: &MissingDependency) -> Vec<String> {
        let remove = asked.change == PackageChange::Remove;
        let mut args = vec![if remove { "remove" } else { "add" }.to_owned()];
        args.extend(["--package".to_owned(), self.member.name.clone()]);
        args.extend(self.old.iter().flat_map(|old| old.table.clone()));
        args.push(match self.old {
            Some(old) if remove => old.key.clone(),
            _ => asked.spec(),
        });
        args
    }
}

impl Member {
    /// Whether the files `path` can be this member's own. Those of a member below its folder are
    /// not.
    fn takes(&self, path: &str, all: &[Self]) -> bool {
        let below = format!("{}/", self.folder);
        let inner: Vec<String> = (all.iter())
            .filter(|m| m.folder.starts_with(&below))
            .map(|m| format!("{}/**", m.folder))
            .collect();
        let (path, folder): (Vec<_>, Vec<_>) =
            (path.split('/').collect(), self.folder.split('/').collect());
        (left_in(&path, &folder).iter()).any(|left| {
            let own = format!("{below}{left}");
            !inner.iter().any(|files| glob_takes_in(files, &own, true))
        })
    }
}

/// What `path` can still mean once it came into `folder`, both by their parts.
fn left_in(path: &[&str], folder: &[&str]) -> Vec<String> {
    // The places in `path` where it can be, each once.
    let mut at = BTreeSet::from([0]);
    for name in folder {
        let mut next = BTreeSet::new();
        while let Some(i) = at.pop_first() {
            match path.get(i) {
                Some(&"**") => {
                    next.insert(i);
                    at.insert(i + 1);
                }
                Some(part) if glob_match(name, part, true) => {
                    next.insert(i + 1);
                }
                _ => {}
            }
        }
        at = next;
    }
    at.into_iter().map(|i| path[i..].join("/")).collect()
}

/// The members with files in the paths `within`. What is there already goes, or gets other
/// versions, only where it is. `None` when no member is a place for the change; a package that
/// none of them has any more is no such case.
fn places<'a>(
    all: &'a [Member],
    asked: &MissingDependency,
    within: &[String],
) -> Option<Vec<Place<'a>>> {
    let plain = |name: &str| name.replace('_', "-");
    let within: Vec<String> = within.iter().map(|path| norm_glob(path)).collect();
    let inside: Vec<&Member> = (all.iter())
        .filter(|m| within.iter().any(|path| m.takes(path, all)))
        .collect();
    if inside.is_empty() {
        return None;
    }
    if asked.change == PackageChange::Add {
        let new = inside.into_iter().map(|member| Place { member, old: None });
        return Some(new.collect());
    }
    let mut having = Vec::new();
    for member in inside {
        let named = member.dependencies.iter();
        let named = named.filter(|d| plain(&d.package) == plain(&asked.name));
        having.extend(named.map(|old| Place {
            member,
            old: Some(old),
        }));
    }
    (asked.change == PackageChange::Remove || !having.is_empty()).then_some(having)
}

/// The commands that make a change, in order. `uv` and `cargo` keep the versions of the other
/// packages; npm and pnpm write no `node_modules`.
fn steps(installer: Installer, folder: &Path, asked: &MissingDependency) -> Vec<Vec<String>> {
    let (name, spec) = (asked.name.as_str(), asked.spec());
    let (remove, upgrade) = (
        asked.change == PackageChange::Remove,
        asked.change == PackageChange::Upgrade,
    );
    let latest = if asked.version_spec.is_none() && upgrade {
        format!("{name}@latest")
    } else {
        spec.clone()
    };
    let steps: Vec<Vec<&str>> = match installer {
        Installer::Uv if remove => vec![vec!["remove", "--no-sync", name]],
        Installer::Uv if upgrade => {
            let base = name.split('[').next().unwrap_or(name);
            vec![vec!["add", "--no-sync", "--upgrade-package", base, &spec]]
        }
        Installer::Uv => vec![vec!["add", "--no-sync", &spec]],
        Installer::Pip => Vec::new(),
        Installer::Npm => {
            let (verb, what) = if remove {
                ("uninstall", name)
            } else {
                ("install", latest.as_str())
            };
            let mut args = vec![verb, "--package-lock-only", "--no-audit", "--no-fund"];
            if Stack::of(name).is_some() {
                // A test runner is no part of the product.
                args.push("--save-dev");
            }
            args.push(what);
            vec![args]
        }
        Installer::Pnpm => {
            let (verb, what) = if remove {
                ("remove", name)
            } else {
                ("add", latest.as_str())
            };
            let mut args = vec![verb, "--config.lockfile-only=true"];
            if folder.join("pnpm-workspace.yaml").is_file() {
                args.push("--workspace-root");
            }
            if !remove && Stack::of(name).is_some() {
                args.push("--save-dev");
            }
            args.push(what);
            vec![args]
        }
        Installer::Go if remove => return vec![vec!["get".to_owned(), format!("{name}@none")]],
        Installer::Go => vec![vec!["get", &latest]],
        Installer::Cargo if upgrade && asked.version_spec.is_none() => {
            vec![vec!["update", "--package", name]]
        }
        Installer::Cargo => {
            let change = if remove {
                vec!["remove", name]
            } else {
                vec!["add", &spec]
            };
            vec![change, vec!["update", "--workspace"]]
        }
    };
    let owned = |args: Vec<&str>| args.into_iter().map(str::to_owned).collect();
    steps.into_iter().map(owned).collect()
}

/// `requirements.txt` after a change: the lines that name the package go, and what it is now
/// comes last. Nothing changes when the one line for it says so already.
fn requirements(text: &str, asked: &MissingDependency) -> String {
    let plain = |line: &str| -> String {
        let end = |c: char| !(c.is_ascii_alphanumeric() || "-_.".contains(c));
        let name = line.trim().split(end).next().unwrap_or_default();
        name.to_ascii_lowercase().replace(['_', '.'], "-")
    };
    let name = plain(&asked.name);
    let (named, others): (Vec<&str>, Vec<&str>) = text.lines().partition(|l| plain(l) == name);
    let spec = asked.spec();
    let mut lines = others;
    if asked.change != PackageChange::Remove {
        if named == [spec.as_str()] {
            return text.to_owned();
        }
        lines.push(&spec);
    }
    lines.iter().map(|line| format!("{line}\n")).collect()
}

fn command(program: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(cwd).env_clear().stdin(Stdio::null());
    cmd.process_group(0).envs(toolchain_env());
    for name in PASSED {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    cmd
}

struct Install<'a> {
    recipe: &'a Recipe,
    folder: &'a Path,
    base: Base<'a>,
    dir: &'a Path,
    stopped: &'a dyn Fn() -> bool,
}

impl Install<'_> {
    fn run(&self) -> Result<(), Problem> {
        if self.dir.exists() {
            writable(self.dir)?;
            fs::remove_dir_all(self.dir)?;
        }
        let project = self.dir.join("project");
        for (name, data) in &self.recipe.files {
            let file = project.join(name);
            fs::create_dir_all(file.parent().ok_or(Problem::Infra)?)?;
            fs::write(file, data)?;
        }
        let venv = self.dir.join("venv");
        let python = venv.join("bin/python");
        let tool = |name: &str| self.base.tools.find(name).ok_or(Problem::NoRunner);
        match self.recipe.installer {
            Installer::Uv => {
                let mut sync = command(&tool("uv")?, &project);
                sync.args(["sync", "--frozen", "--no-install-workspace"])
                    .args(["--all-groups", "--all-extras", "--python"])
                    .arg(self.base.python)
                    .env("UV_PROJECT_ENVIRONMENT", &venv)
                    .env("UV_LINK_MODE", "copy");
                self.step(sync)?;
                if !self.has_pytest(&python)? {
                    let mut add = command(&tool("uv")?, &project);
                    add.args(["pip", "install", "--python"])
                        .arg(&python)
                        .arg("pytest")
                        .env("UV_LINK_MODE", "copy");
                    self.step(add)?;
                }
            }
            Installer::Pip => {
                let mut make = command(self.base.python, &project);
                make.args(["-m", "venv"]).arg(&venv);
                self.step(make)?;
                let pip = || {
                    let mut cmd = command(&python, &project);
                    cmd.args(["-m", "pip", "install", "--no-input"])
                        .arg("--disable-pip-version-check");
                    cmd
                };
                let mut install = pip();
                for name in [
                    "requirements.txt",
                    "requirements-dev.txt",
                    "requirements-test.txt",
                ] {
                    if self.recipe.files.contains_key(name) {
                        install.args(["-r", name]);
                    }
                }
                self.step(install)?;
                if !self.has_pytest(&python)? {
                    let mut add = pip();
                    add.arg("pytest");
                    self.step(add)?;
                }
            }
            Installer::Npm => {
                let mut ci = command(&tool("npm")?, &project);
                ci.args(["ci", "--no-audit", "--no-fund"]);
                self.step(ci)?;
            }
            Installer::Pnpm => {
                let mut install = command(&tool("pnpm")?, &project);
                install.args(["install", "--frozen-lockfile"]).args([
                    "--config.package-import-method=copy",
                    "--config.confirm-modules-purge=false",
                ]);
                self.step(install)?;
            }
            Installer::Go => {
                let mut download = command(&tool("go")?, self.folder);
                download
                    .args(["mod", "download"])
                    .env("GOMODCACHE", self.dir.join("mod"));
                self.step(download)?;
            }
            Installer::Cargo => {
                // Cargo wants the targets of the manifests too, so it reads the copy.
                let mut fetch = command(&tool("cargo")?, self.folder);
                fetch
                    .args(["fetch", "--locked"])
                    .env("CARGO_HOME", self.dir.join("cargo"));
                self.step(fetch)?;
            }
        }
        for lib in fs::read_dir(venv.join("lib")).into_iter().flatten() {
            let packages = lib?.path().join("site-packages");
            if packages.is_dir() {
                fs::write(packages.join("orch-project.pth"), OWN_CODE)?;
            }
        }
        read_only(self.dir)?;
        fs::write(self.dir.join("ready"), "")?;
        fs::set_permissions(self.dir.join("ready"), fs::Permissions::from_mode(0o444))?;
        Ok(())
    }

    /// One command of the installation. What it says goes to `install.log`.
    fn step(&self, cmd: Command) -> Result<(), Problem> {
        let output = execute(cmd, INSTALL_TIMEOUT, TAIL, true, self.stopped)?;
        fs::write(self.dir.join("install.log"), &output.stdout)?;
        if output.exit == 0 {
            Ok(())
        } else {
            Err(Problem::Failed)
        }
    }

    fn has_pytest(&self, python: &Path) -> Result<bool, Problem> {
        let mut cmd = command(python, self.dir);
        cmd.args(["-I", "-c", "import pytest"]);
        Ok(execute(cmd, INSTALL_TIMEOUT, TAIL, true, self.stopped)?.exit == 0)
    }
}

/// Take the write permission from everything under `dir`, but not from `dir` itself.
fn read_only(dir: &Path) -> io::Result<()> {
    each(dir, &|path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode & !0o222))
    })
}

fn writable(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            let mode = entry.metadata()?.permissions().mode();
            fs::set_permissions(entry.path(), fs::Permissions::from_mode(mode | 0o700))?;
            writable(&entry.path())?;
        }
    }
    Ok(())
}

fn each(dir: &Path, change: &dyn Fn(&Path, u32) -> io::Result<()>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            each(&entry.path(), change)?;
        }
        change(
            &entry.path(),
            entry.metadata()?.permissions().mode() & 0o7777,
        )?;
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::test_program::install;

    /// A machine with fake package managers, and a project.
    struct Machine {
        root: tempfile::TempDir,
        tools: Tools,
    }

    const LOCK: &str = r#"{"packages":{"node_modules/vitest":{"version":"3.0.0"}}}"#;
    /// Installs the way npm lays packages out: a program, a scoped package and a link to a
    /// package of the workspace.
    pub(in crate::manager) const NPM: &str = r#"#!/bin/sh
[ "$1" = --version ] && { echo 10.0.0; exit 0; }
echo "run $*" >> "$HOME_OF_TEST/npm.log"
[ -n "$GITHUB_TOKEN" ] && exit 9
case "$1" in install|uninstall)
  echo '{"packages":{"changed":{}}}' > package-lock.json
  for what in "$@"; do :; done
  echo "{\"$1\":\"$what\"}" > package.json
  exit 0;;
esac
grep -q broken package-lock.json && { echo 'npm error 404 no such package'; exit 1; }
mkdir -p node_modules/.bin node_modules/vitest node_modules/@scope/a
echo "$VITEST" > node_modules/vitest/vitest.mjs
ln -s ../vitest/vitest.mjs node_modules/.bin/vitest
echo a > node_modules/@scope/a/index.js
ln -s ../packages/own node_modules/own
"#;

    /// A Cargo workspace of the members `a` and `b`, whose top is no package. Its registry is a
    /// folder with the packages `tiny` and `small`, so that cargo needs no network.
    pub(in crate::manager) fn workspace() -> Vec<(&'static str, &'static str)> {
        const SUM: &str = "{\"files\":{}}";
        vec![
            (
                ".cargo/config.toml",
                "[source.crates-io]\nreplace-with = \"here\"\n\n[source.here]\ndirectory = \"vendor\"\n",
            ),
            (
                "Cargo.lock",
                "version = 4\n\n[[package]]\nname = \"a\"\nversion = \"0.1.0\"\n\n\
                 [[package]]\nname = \"b\"\nversion = \"0.1.0\"\n",
            ),
            (
                "Cargo.toml",
                "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n",
            ),
            (
                "crates/a/Cargo.toml",
                "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("crates/a/src/lib.rs", ""),
            (
                "crates/b/Cargo.toml",
                "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("crates/b/src/lib.rs", ""),
            ("vendor/small/.cargo-checksum.json", SUM),
            (
                "vendor/small/Cargo.toml",
                "[package]\nname = \"small\"\nversion = \"0.3.0\"\nedition = \"2021\"\n",
            ),
            ("vendor/small/src/lib.rs", ""),
            ("vendor/tiny/.cargo-checksum.json", SUM),
            (
                "vendor/tiny/Cargo.toml",
                "[package]\nname = \"tiny\"\nversion = \"1.2.3\"\nedition = \"2021\"\n",
            ),
            ("vendor/tiny/src/lib.rs", ""),
        ]
    }

    impl Machine {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let bin = root.path().join("bin");
            fs::create_dir(&bin).unwrap();
            fs::create_dir(root.path().join("project")).unwrap();
            install(&bin.join("node"), "#!/bin/sh\necho v24.0.0\n");
            let npm = NPM.replace("$HOME_OF_TEST", root.path().to_str().unwrap());
            install(&bin.join("npm"), &npm);
            let tools = Tools::new(bin.into());
            Self { root, tools }
        }

        fn project(&self) -> PathBuf {
            self.root.path().join("project")
        }

        fn write(&self, name: &str, text: &str) {
            let file = self.project().join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }

        fn cache(&self) -> Cache {
            Cache::of(&StatePaths::new(self.root.path().join("state")))
        }

        fn get(&self, python: &Path) -> Result<Environment, Failure> {
            let stack = if self.project().join("requirements.txt").exists() {
                Stack::Pytest
            } else {
                Stack::Vitest
            };
            let recipe = Recipe::read(stack, &self.project()).expect("a lock file");
            let base = Base {
                python,
                identity: "one",
                tools: &self.tools,
            };
            self.cache().get(&recipe, &self.project(), base, &|| false)
        }

        fn runs(&self, log: &str) -> usize {
            let text = fs::read_to_string(self.root.path().join(log)).unwrap_or_default();
            text.lines().count()
        }
    }

    #[test]
    fn one_environment_is_made_for_a_lock_file_and_a_new_one_for_the_next() {
        let machine = Machine::new();
        assert_eq!(Recipe::read(Stack::Vitest, &machine.project()), None);
        machine.write("package.json", "{}");
        machine.write("package-lock.json", LOCK);
        machine.write("packages/own/package.json", "{}");
        assert_eq!(Recipe::read(Stack::Go, &machine.project()), None);

        let none = Path::new("/nowhere/python");
        let first = machine.get(none).unwrap();
        assert_eq!(machine.get(none).unwrap(), first);
        assert_eq!(machine.runs("npm.log"), 1);
        assert_eq!(
            machine.cache().project(&machine.project()),
            Some(first.clone()).into()
        );
        // Nothing in it can be changed by mistake.
        let package = first.dir.join("project/node_modules/vitest");
        for path in [package.clone(), package.join("vitest.mjs")] {
            let mode = path.metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o222, 0, "{}", path.display());
        }

        machine.write("package-lock.json", &LOCK.replace("3.0.0", "3.1.0"));
        assert_eq!(
            machine.cache().project(&machine.project()),
            Project::default()
        );
        assert_ne!(machine.get(none).unwrap().dir, first.dir);
        assert_eq!(machine.runs("npm.log"), 2);
        assert!(first.dir.join("ready").is_file());
    }

    #[test]
    fn a_copy_gets_a_folder_of_its_own_with_links_to_the_packages() {
        let machine = Machine::new();
        machine.write("package.json", "{}");
        machine.write("package-lock.json", LOCK);
        machine.write("packages/own/package.json", "{\"name\":\"own\"}");
        let made = machine.get(Path::new("/nowhere/python")).unwrap();
        made.attach(&machine.project()).unwrap();

        let modules = machine.project().join("node_modules");
        fs::create_dir(modules.join(".vite")).unwrap();
        assert!(!made.dir.join("project/node_modules/.vite").exists());
        assert!(modules.join(".bin/vitest").is_file());
        assert!(modules.join("@scope/a/index.js").is_file());
        // A package of the workspace is the copy's, not the one there was at installation.
        assert_eq!(
            modules.join("own").canonicalize().unwrap(),
            machine
                .project()
                .join("packages/own")
                .canonicalize()
                .unwrap()
        );
        // A folder that is there already stays.
        made.attach(&machine.project()).unwrap();
    }

    #[test]
    fn a_change_and_the_installation_use_the_same_lock_file() {
        let machine = Machine::new();
        machine.write("package.json", "{}");
        machine.write("package-lock.json", LOCK);
        machine.write("pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
        let recipe = Recipe::read(Stack::Vitest, &machine.project()).unwrap();
        assert_eq!(
            Some(recipe.installer()),
            Installer::keeps(Ecosystem::Npm, &machine.project())
        );
    }

    #[test]
    fn a_failed_installation_says_why_and_rests() {
        let machine = Machine::new();
        machine.write("package.json", "{}");
        machine.write("package-lock.json", "broken");
        let none = Path::new("/nowhere/python");
        for _ in 0..2 {
            let failed = machine.get(none).unwrap_err();
            assert_eq!(failed.log, ["npm error 404 no such package"]);
        }
        assert_eq!(machine.runs("npm.log"), 1);
        assert_eq!(
            machine.cache().project(&machine.project()),
            Project::default()
        );
        // A person who tries again does not have to wait.
        machine.cache().forget_failures();
        assert!(machine.get(none).is_err());
        assert_eq!(machine.runs("npm.log"), 2);
    }

    fn asked(
        ecosystem: Ecosystem,
        name: &str,
        spec: &str,
        change: PackageChange,
    ) -> MissingDependency {
        MissingDependency {
            ecosystem,
            name: name.to_owned(),
            version_spec: (!spec.is_empty()).then(|| spec.to_owned()),
            change,
            reason: String::new(),
        }
    }

    #[test]
    fn a_change_of_the_packages_is_made_by_the_projects_own_manager() {
        use Ecosystem::{Crates, Go, Npm, Pypi};
        use PackageChange::{Add, Remove, Upgrade};
        let machine = Machine::new();
        let base = Base {
            python: Path::new("/nowhere/python"),
            identity: "one",
            tools: &machine.tools,
        };
        let change = |what: &MissingDependency| {
            let made = change(base, &machine.project(), what, &[], &|| false)?;
            let Change::Made {
                installer, files, ..
            } = made
            else {
                panic!("{made:?}");
            };
            Ok::<_, Failure>((installer, files))
        };
        let react = asked(Npm, "react", "^18", Add);
        assert!(change(&react).unwrap_err().log[0].contains("no known npm"));

        machine.write("package.json", "{}");
        machine.write("package-lock.json", LOCK);
        let (installer, files) = change(&react).unwrap();
        assert_eq!(installer, Installer::Npm);
        assert_eq!(
            files,
            [
                (
                    "package-lock.json".to_owned(),
                    b"{\"packages\":{\"changed\":{}}}\n".to_vec()
                ),
                (
                    "package.json".to_owned(),
                    b"{\"install\":\"react@^18\"}\n".to_vec()
                ),
            ]
        );
        // The same answer again changes no file.
        assert_eq!(change(&react).unwrap().1, []);
        assert_eq!(
            change(&asked(Npm, "react", "", Remove)).unwrap().1[0].1,
            b"{\"uninstall\":\"react\"}\n"
        );

        // pip has no command for it: the manager writes the line.
        machine.write("requirements.txt", "# ours\nPandas==1.5  # old\nattrs\n");
        for (what, now) in [
            (
                asked(Pypi, "pandas", ">=2", Upgrade),
                "# ours\nattrs\npandas>=2\n",
            ),
            (asked(Pypi, "attrs", "", Remove), "# ours\npandas>=2\n"),
            (
                asked(Pypi, "ruff", "0.9", Add),
                "# ours\npandas>=2\nruff==0.9\n",
            ),
        ] {
            let (installer, files) = change(&what).unwrap();
            assert_eq!(installer, Installer::Pip);
            let now = ("requirements.txt".to_owned(), now.as_bytes().to_vec());
            assert_eq!(files, [now]);
        }

        // No environment is made from a file that installs the project itself: what it names comes
        // from the Python that runs orch, and only the person installs there.
        let pandas = asked(Pypi, "pandas", ">=2", Add);
        machine.write("requirements.txt", "-e .\nattrs\n");
        let why = change(&pandas).unwrap_err().log;
        assert!(why[0].contains("pandas>=2"), "{why:?}");
        assert!(change(&asked(Pypi, "attrs", "", Remove)).is_ok());
        // A line that is there already stays where it is.
        machine.write("requirements.txt", "-e .\npandas>=2\nattrs\n");
        assert_eq!(change(&pandas).unwrap().1, []);

        let folder = machine.project();
        let line = |installer, what: &MissingDependency| {
            let steps = steps(installer, &folder, what);
            let lines: Vec<_> = steps.iter().map(|args| args.join(" ")).collect();
            lines.join("; ")
        };
        for (installer, what, args) in [
            (
                Installer::Uv,
                asked(Pypi, "pandas[excel]", ">=2", Upgrade),
                "add --no-sync --upgrade-package pandas pandas[excel]>=2",
            ),
            (
                Installer::Uv,
                asked(Pypi, "pandas", "", Remove),
                "remove --no-sync pandas",
            ),
            (
                Installer::Pnpm,
                asked(Npm, "@scope/a", "", Upgrade),
                "add --config.lockfile-only=true @scope/a@latest",
            ),
            (
                Installer::Pnpm,
                asked(Npm, "vitest", "", Add),
                "add --config.lockfile-only=true --save-dev vitest",
            ),
            (
                Installer::Go,
                asked(Go, "golang.org/x/text", "v0.20.0", Add),
                "get golang.org/x/text@v0.20.0",
            ),
            (
                Installer::Go,
                asked(Go, "golang.org/x/text", "", Remove),
                "get golang.org/x/text@none",
            ),
            (
                Installer::Cargo,
                asked(Crates, "serde", "1", Add),
                "add serde@1; update --workspace",
            ),
            (
                Installer::Cargo,
                asked(Crates, "serde", "", Upgrade),
                "update --package serde",
            ),
        ] {
            assert_eq!(line(installer, &what), args);
        }
    }

    /// A Python whose venv has the same script for its interpreter. pytest is not among the
    /// requirements, so it comes after them.
    #[test]
    fn a_python_project_gets_an_interpreter_with_its_packages_and_pytest() {
        let machine = Machine::new();
        let python = machine.root.path().join("bin/python3");
        let script = r#"#!/bin/sh
echo "$*" >> "ROOT/python.log"
case "$*" in
  "-m venv "*) mkdir -p "$3/bin" "$3/lib/python3.14/site-packages"; cp "$0" "$3/bin/python";;
  *"import pytest"*) [ -f "ROOT/has-pytest" ];;
  *" pytest") touch "ROOT/has-pytest";;
esac
"#;
        install(
            &python,
            &script.replace("ROOT", machine.root.path().to_str().unwrap()),
        );
        machine.write("requirements.txt", "attrs==25.1.0\n");
        machine.write("requirements-test.txt", "pytest-cov\n");
        // The environment of an orch that left requirements-test.txt out has the same files.
        let recipe = Recipe::read(Stack::Pytest, &machine.project()).unwrap();
        let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
        let digest = recipe.digest_of("1");
        let old = crate::hex::sha256([&*digest, os, arch, "one"].join("\n"));
        let root = machine.cache().root;
        fs::create_dir_all(root.join(&old)).unwrap();
        fs::write(root.join(&old).join("ready"), "").unwrap();
        symlink(&old, root.join(format!("last-{digest}"))).unwrap();
        let known = machine.cache().project(&machine.project());
        assert!(known.packages.is_empty());
        let made = machine.get(&python).unwrap();
        assert!(!made.dir.ends_with(&old));
        assert_eq!(machine.get(&python).unwrap(), made);
        let log = fs::read_to_string(machine.root.path().join("python.log")).unwrap();
        let lines: Vec<_> = log.lines().collect();
        assert!(lines[0].starts_with("-m venv "), "{log}");
        assert!(
            lines[1].ends_with("-r requirements.txt -r requirements-test.txt"),
            "{log}"
        );
        assert!(lines[3].ends_with(" pytest"), "{log}");
        assert_eq!(lines.len(), 4);

        let project = machine.cache().project(&machine.project());
        let own = made.python().unwrap();
        assert!(own.is_file());
        let packages = made.dir.join("venv/lib/python3.14/site-packages");
        assert!(packages.join("orch-project.pth").is_file());
        assert_eq!(project.program("/opt/python3.14"), own);
        assert_eq!(project.program("pythonista"), Path::new("pythonista"));
        let vars = project.vars(OsStr::new("/usr/bin"));
        let path = &vars.iter().find(|(n, _)| n == "PATH").unwrap().1;
        let bin = own.parent().unwrap().to_str().unwrap();
        assert_eq!(path.to_str(), Some(&*format!("{bin}:/usr/bin")));
    }

    #[test]
    fn requirements_go_with_the_files_they_name_unless_they_install_the_project() {
        let machine = Machine::new();
        let recipe = || Recipe::read(Stack::Pytest, &machine.project());
        machine.write("requirements.txt", "-r requirements/dev.txt  # and more\n");
        machine.write(
            "requirements/dev.txt",
            "--requirement=base.txt\n-c ../pins.txt\n",
        );
        machine.write("requirements/base.txt", "attrs==25.1.0\n-r dev.txt\n");
        machine.write("pins.txt", "pluggy==1.6.0\n");
        let first = recipe().unwrap();
        let names: Vec<_> = first.files.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            [
                "pins.txt",
                "requirements.txt",
                "requirements/base.txt",
                "requirements/dev.txt",
            ]
        );
        machine.write("requirements/base.txt", "attrs==25.2.0\n");
        assert_ne!(recipe().unwrap().digest(), first.digest());

        for line in ["-e .", ".[dev]", "--editable lib", "-r ../../other.txt"] {
            machine.write("requirements/base.txt", &format!("attrs\n{line}\n"));
            assert_eq!(recipe(), None, "{line}");
        }
    }

    #[test]
    fn a_project_imports_its_own_code_from_the_copy_it_runs_in() {
        let Some(python) = crate::manager::local::test_python::python() else {
            return;
        };
        let machine = Machine::new();
        machine.write("src/own/__init__.py", "");
        // Later than what is installed.
        machine.write("src/json.py", "");
        let code = format!("{OWN_CODE}import json, own; print(json.dumps(own.__file__))");
        let run = |folder: PathBuf| {
            let mut cmd = command(&python, &folder);
            cmd.args(["-I", "-c", &code]);
            execute(cmd, INSTALL_TIMEOUT, TAIL, true, &|| false).unwrap()
        };
        let out = run(machine.project());
        let said = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.exit, 0, "{said}");
        assert!(said.contains("project/src/own/__init__.py"), "{said}");
        assert_ne!(run(machine.root.path().to_owned()).exit, 0);
    }

    #[test]
    fn what_is_left_of_a_path_in_a_folder_is_told_once_each() {
        let left = |path: &str, folder: &str| {
            let (path, folder): (Vec<_>, Vec<_>) =
                (path.split('/').collect(), folder.split('/').collect());
            left_in(&path, &folder)
        };
        assert_eq!(left("crates/a*/child/src/**", "crates/a"), ["child/src/**"]);
        assert_eq!(left("crates/**/src", "crates/a"), ["**/src"]);
        assert_eq!(
            left("crates/**/**/src", "crates/a"),
            ["**/**/src", "**/src"]
        );
        assert_eq!(left("crates/b/**", "crates/a"), [""; 0]);
        // Each place in the path at most once, however many ways lead there.
        let (path, folder) = (["**/a"; 6].join("/"), ["a"; 10].join("/"));
        assert!(left(&path, &folder).len() <= 12);
    }

    #[test]
    fn a_lock_file_without_packages_needs_no_environment() {
        let machine = Machine::new();
        machine.write("Cargo.lock", "version = 3\n\n[[package]]\nname = \"a\"\n");
        assert_eq!(Recipe::read(Stack::Cargo, &machine.project()), None);
        machine.write(
            "Cargo.lock",
            "version = 3\n\n[[package]]\nname = \"b\"\nsource = \"registry+x\"\n",
        );
        assert!(Recipe::read(Stack::Cargo, &machine.project()).is_some());
        // A link could lead anywhere.
        fs::remove_file(machine.project().join("Cargo.lock")).unwrap();
        symlink("/etc/hosts", machine.project().join("Cargo.lock")).unwrap();
        assert_eq!(Recipe::read(Stack::Cargo, &machine.project()), None);
    }
}
