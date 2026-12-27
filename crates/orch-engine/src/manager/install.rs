//! What the first run makes before a manager can start (DESIGN.md §23.1, §25.1; Python
//! reference `src/orch/control/init.py` and the import in `src/orch/manager/ops.py`): the
//! private state and configuration folders, the database, the first control files for the
//! CLIs that were found, and the row and empty canonical repository of the person's folder.
//!
//! Nothing here overwrites a file, and a folder Screen 0 refuses leaves nothing behind.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use orch_contract::{
    DetectReport, DisplayText, DoctorReport, FolderKind, JudgeDiversity, MessageKey, MessageRef,
    PersonalSkill, RouteProposal, TextOrigin, TodoItem,
};
use orch_store::read;
use orch_store::work::{self, RepoRow};
use orch_store::write::{IdKind, kv_set};
use orch_store::{Connection, StoreError};

use super::apply::{self, ApplyFailure};
use super::{Error, live, runtime};
use crate::gitops::{Canonical, Git, GitOptions};
use crate::phase0::folder::{self, FolderGuard};
use crate::phase0::seed;
use crate::policy::{edit, init};
use crate::router::Offering;
use crate::skills;
use crate::state::{StatePaths, root_owned_or_absent};
use crate::uxview::doctor::{self, DoctorInputs};

const MANAGER_GITCONFIG: &str = "\
# Written by agent-orchestrator. Workers use this file as GIT_CONFIG_GLOBAL.
# No credential.helper on purpose (DESIGN 7.2).
[core]
\thooksPath = /dev/null
\tfsmonitor = false
[credential]
\thelper =
";
/// Why the installation or the folder was not made ready.
#[derive(Debug)]
pub enum InstallError {
    /// The configuration or state root is another user's, or cannot be made private.
    Root,
    /// Screen 0 refuses this folder (§25.1).
    FolderRefused,
    /// The repository has no commit to start from.
    NoCommit,
    /// The repository has commits, but no branch to start from can be told.
    NoBranch,
    /// None of the CLIs found can fill the roles.
    NoCli,
    /// The control files are refused or cannot be read.
    Control,
    /// A turn or another login uses this managed login.
    LoginBusy,
    Manager(Error),
}

impl From<Error> for InstallError {
    fn from(e: Error) -> Self {
        Self::Manager(e)
    }
}

impl From<orch_store::StoreError> for InstallError {
    fn from(e: orch_store::StoreError) -> Self {
        Self::Manager(Error::Store(e))
    }
}

type Result<T> = std::result::Result<T, InstallError>;

/// Make what is missing of the state root, the configuration root and the database. A folder
/// of ours that is open to others is made private again; one that is not ours is an error.
///
/// # Errors
/// [`InstallError::Root`], or a database failure.
pub fn prepare(paths: &StatePaths, config_root: &Path) -> Result<()> {
    if !paths.root.is_absolute()
        || !config_root.is_absolute()
        || !root_owned_or_absent(&paths.root)
        || !root_owned_or_absent(config_root)
    {
        return Err(InstallError::Root);
    }
    private_dir(&paths.root)?;
    for name in [
        "sockets",
        "sockets/human",
        "sockets/worker",
        "repos",
        "worktrees",
        "attempts",
        "cli",
        "agy-homes",
        "codex-homes",
        "artifacts",
        "logs",
    ] {
        private_dir(&paths.root.join(name))?;
    }
    // A person may keep the configuration root elsewhere behind a link.
    if !config_root.is_dir() {
        private_dir(config_root)?;
    }
    private_dir(&config_root.join("control"))?;
    init::write_new(&paths.root.join("gitconfig"), MANAGER_GITCONFIG)
        .map_err(|_| InstallError::Root)?;
    // An older database is upgraded by the manager, under its lock and with a backup.
    let mut conn = orch_store::open(paths.db())?;
    if orch_store::user_version(&conn)? == 0 {
        orch_store::migrate(&mut conn)?;
    }
    Ok(())
}

fn private_dir(path: &Path) -> Result<()> {
    match DirBuilder::new().recursive(true).mode(0o700).create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(InstallError::Root),
    }
    let meta = path.symlink_metadata().map_err(|_| InstallError::Root)?;
    // SAFETY: getuid has no preconditions.
    if !meta.is_dir() || meta.uid() != unsafe { libc::getuid() } {
        return Err(InstallError::Root);
    }
    if meta.mode() & 0o077 != 0 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|_| InstallError::Root)?;
    }
    Ok(())
}

/// The folder of one managed login (§6.3), kept from the turns that use it while this lives.
#[derive(Debug)]
pub struct LoginHome {
    pub path: PathBuf,
    _seat: Option<super::turn::Seat>,
    folder: Option<fs::File>,
}

impl Drop for LoginHome {
    fn drop(&mut self) {
        // A program started meanwhile holds a copy of the descriptor until it runs, and with it
        // the lock.
        if let Some(folder) = &self.folder {
            let _ = folder.unlock();
        }
    }
}

/// Make the managed login folder `number` of `harness` when it is missing, open to its owner
/// only. The person logs in there, and nothing in it is ever read.
///
/// # Errors
/// [`InstallError::Root`] for a folder that cannot be made private, or a number out of 1 to 8;
/// [`InstallError::LoginBusy`] while a turn uses it.
pub fn login_home(paths: &StatePaths, harness: &str, number: u8) -> Result<LoginHome> {
    if !(1..=8).contains(&number) {
        return Err(InstallError::Root);
    }
    let path = paths.root.join(format!("{harness}-homes/{number}"));
    private_dir(&path)?;
    // Each CLI's turns hold their home in their own way.
    let (mut seat, mut folder) = (None, None);
    if harness == "agy" {
        let free = super::turn::Seat::acquire(paths, number).map_err(|_| InstallError::Root)?;
        seat = Some(free.ok_or(InstallError::LoginBusy)?);
    } else {
        let held = fs::File::open(&path).map_err(|_| InstallError::Root)?;
        held.try_lock().map_err(|e| match e {
            fs::TryLockError::WouldBlock => InstallError::LoginBusy,
            fs::TryLockError::Error(_) => InstallError::Root,
        })?;
        folder = Some(held);
    }
    Ok(LoginHome {
        path,
        _seat: seat,
        folder,
    })
}

/// The CLIs the control files may name. Claude Code takes its tier names as model names; the
/// others need the names of models their login can call.
#[derive(Clone, Debug, Default)]
pub struct Found {
    pub claude: bool,
    pub agy: Option<Models>,
    pub codex: Option<Models>,
}

impl Found {
    /// The CLIs the first control files would name: none when what was found cannot fill the
    /// roles.
    #[must_use]
    pub fn harnesses(&self) -> Vec<&'static str> {
        let chosen = self.chosen().unwrap_or_default();
        chosen.iter().map(|(cli, _)| cli.harness).collect()
    }

    /// The same without the CLIs named in `left_out`.
    #[must_use]
    pub fn without(mut self, left_out: &[String]) -> Self {
        let out = |harness: &str| left_out.iter().any(|name| name == harness);
        self.claude &= !out("claude");
        self.agy.take_if(|_| out("agy"));
        self.codex.take_if(|_| out("codex"));
        self
    }

    /// The CLIs that fill the roles together, the first of them in the lead. A single model
    /// does too: the person is asked at the first judgement whether it may judge its own work
    /// (§23.1, §34 question 2).
    fn chosen(&self) -> Option<Vec<(&'static Cli, Option<Models>)>> {
        let all: Vec<_> = CLIS
            .iter()
            .filter_map(|cli| Some((cli, cli.models(self)?)))
            .collect();
        (!all.is_empty()).then_some(all)
    }
}

/// The models of one login.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Models {
    /// The one that plans and builds.
    pub main: String,
    /// Another one, which judges the first while no other CLI does: a Claude model for agy
    /// (§0 decision 5), another OpenAI model for Codex.
    pub second: Option<String>,
}

/// A CLI as the control files name it, with the vendor of each alias.
struct Cli {
    harness: &'static str,
    route: &'static str,
    main: (&'static str, &'static str),
    second: (&'static str, &'static str),
}

/// In the order the first control files prefer them.
const CLIS: [Cli; 3] = [
    Cli {
        harness: "claude",
        route: "claude_plan",
        main: ("default", "anthropic"),
        second: ("alt_tier", "anthropic"),
    },
    Cli {
        harness: "agy",
        route: "google_plan",
        main: ("default", "google"),
        second: ("judge", "anthropic"),
    },
    Cli {
        harness: "codex",
        route: "codex_chatgpt",
        main: ("writer", "openai"),
        second: ("judge", "openai"),
    },
];

/// Where an offering goes in a role's list.
#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    First,
    Last,
}

impl Cli {
    /// The models of `found` for this CLI: `None` when it is not there, or its model has no
    /// name a control file can hold. The shipped aliases already name Claude Code's.
    fn models(&self, found: &Found) -> Option<Option<Models>> {
        let ours = match self.harness {
            "claude" => return found.claude.then_some(None),
            "agy" => &found.agy,
            _ => &found.codex,
        };
        let named =
            |m: &String| !m.is_empty() && !m.contains(['"', '\\']) && !m.contains(char::is_control);
        let ours = ours.as_ref().filter(|m| named(&m.main))?;
        Some(Some(Models {
            main: ours.main.clone(),
            second: ours.second.clone().filter(named),
        }))
    }

    /// Its offerings in the lead, with its second model where it has one: alone the two judge
    /// each other (§8.4).
    fn lead(&self, two: bool, alone: bool) -> Vec<(&'static str, &'static str, &'static str)> {
        let main = self.main.0;
        let second = if two { self.second.0 } else { main };
        // Gemini builds and the Claude model in agy judges (§23.1).
        let chore = if self.harness == "agy" { main } else { second };
        let mut all = vec![
            ("plan", main, "high"),
            ("test", second, "high"),
            ("build", main, "high"),
            ("verify", second, "high"),
            ("chore", chore, "medium"),
        ];
        if alone && two {
            all.push(("verify", main, "high"));
        }
        all
    }

    /// Its offerings beside another CLI: first where it checks the other's work (§3.1, §8.4),
    /// last where it works.
    fn beside(&self) -> Vec<(&'static str, &'static str, End)> {
        vec![
            ("plan", "high", End::Last),
            ("test", "high", End::First),
            ("build", "high", End::Last),
            ("verify", "high", End::First),
            ("chore", "medium", End::Last),
        ]
    }

    fn offering(&self, alias: &str, effort: &str) -> toml::Table {
        [
            ("harness", self.harness),
            ("route", self.route),
            ("model", alias),
            ("effort", effort),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.into()))
        .collect()
    }

    /// `routes` with this CLI beside those it names.
    fn routed(&self, routes: String) -> Option<String> {
        self.beside()
            .into_iter()
            .try_fold(routes, |text, (role, effort, end)| {
                with_offering(&text, role, &self.offering(self.main.0, effort), end)
            })
    }

    /// `aliases` with this CLI's models. A model the person already named stays.
    fn aliased(&self, aliases: String, models: &Models, two: bool) -> Option<String> {
        let mut text = aliases;
        let second = models.second.as_ref().filter(|_| two);
        for ((alias, vendor), model) in [(self.main, Some(&models.main)), (self.second, second)] {
            let Some(model) = model else { continue };
            let tables = ["harness", self.harness, alias];
            let old: toml::Table = toml::from_str(&text).ok()?;
            let theirs = tables
                .iter()
                .try_fold(&toml::Value::Table(old), |t, k| t.get(k))
                .cloned();
            let theirs = theirs.as_ref().and_then(|t| t.get("model")?.as_str());
            if theirs.is_some_and(|m| !m.trim().is_empty()) {
                continue;
            }
            for (key, value) in [("model", model.as_str()), ("vendor", vendor)] {
                text = edit::set_in(&text, &tables, key, Some(&value.into()))
                    .ok()?
                    .text;
            }
        }
        Some(text)
    }
}

/// The model the shipped aliases name for `cli`.
fn shipped_model(cli: &Cli) -> Option<Models> {
    let aliases: toml::Table = toml::from_str(init::template_text("aliases.toml")?).ok()?;
    let alias = aliases.get("harness")?.get(cli.harness)?.get(cli.main.0)?;
    Some(Models {
        main: alias.get("model")?.as_str()?.to_owned(),
        second: None,
    })
}

/// `routes` with `offering` in the list of `role`. A list with one offering to a line, as the
/// shipped file has them, keeps its comments.
fn with_offering(routes: &str, role: &str, offering: &toml::Table, end: End) -> Option<String> {
    let mut want: toml::Table = toml::from_str(routes).ok()?;
    let list = want.get_mut("roles")?.get_mut(role)?.get_mut("offerings")?;
    let items = list.as_array_mut()?;
    let index = if end == End::First { 0 } else { items.len() };
    items.insert(index, toml::Value::Table(offering.clone()));
    let list = list.clone();
    let line = |key: &str| offering[key].as_str().unwrap_or_default();
    let line = format!(
        "  {{ harness = \"{}\", route = \"{}\", model = \"{}\", effort = \"{}\" }},\n",
        line("harness"),
        line("route"),
        line("model"),
        line("effort"),
    );
    in_place(routes, role, &line, end)
        .filter(|text| toml::from_str::<toml::Table>(text).is_ok_and(|t| t == want))
        .or_else(|| {
            let whole = edit::set_in(routes, &["roles", role], "offerings", Some(&list)).ok()?;
            Some(whole.text)
        })
}

fn in_place(routes: &str, role: &str, line: &str, end: End) -> Option<String> {
    const LIST: &str = "\nofferings = [\n";
    let table = routes.find(&format!("[roles.{role}]"))?;
    let first = table + routes[table..].find(LIST)? + LIST.len();
    // From the line break before the list, so that an empty list ends too.
    let last = first + routes[first - 1..].find("\n]")?;
    let (head, tail) = routes.split_at(if end == End::First { first } else { last });
    Some(format!("{head}{line}{tail}"))
}

/// Whether the first control files name the second model of a CLI too: the shipped aliases name
/// two of Claude Code, and the others need theirs only to judge themselves.
fn two(models: &Option<Models>, alone: bool) -> bool {
    models.as_ref().is_none_or(|m| alone && m.second.is_some())
}

type Offered = (&'static Cli, &'static str, &'static str);

/// The offerings of every role in the first control files, in the order they are tried: the
/// lead CLI's, and those of the others around them.
fn first_roles(clis: &[(&'static Cli, Option<Models>)]) -> Vec<(&'static str, Vec<Offered>)> {
    let Some(((lead, models), others)) = clis.split_first() else {
        return Vec::new();
    };
    let alone = others.is_empty();
    let mut roles = ["plan", "test", "build", "verify", "chore"].map(|r| (r, Vec::new()));
    let mut put = |name: &str, offered: Offered, end: End| {
        if let Some((_, list)) = roles.iter_mut().find(|(role, _)| *role == name) {
            let at = if end == End::First { 0 } else { list.len() };
            list.insert(at, offered);
        }
    };
    for (role, alias, effort) in lead.lead(two(models, alone), alone) {
        put(role, (*lead, alias, effort), End::Last);
    }
    for (cli, _) in others {
        for (role, effort, end) in cli.beside() {
            put(role, (*cli, cli.main.0, effort), end);
        }
    }
    roles.into()
}

/// Put what [`write_control`] would write for `found` into the proposal of the first-run page
/// (§23.1): the roles, how the judge differs from the writer and the warning that follows.
pub fn propose(report: &mut DetectReport, found: &Found) {
    let clis = found.chosen().unwrap_or_default();
    let alone = clis.len() == 1;
    let vendors: BTreeSet<&str> = clis
        .iter()
        .flat_map(|(cli, models)| {
            let second = alone && two(models, alone);
            [Some(cli.main.1), second.then_some(cli.second.1)]
        })
        .flatten()
        .collect();
    let single = alone && !clis.iter().any(|(_, models)| two(models, alone));
    let proposal = &mut report.proposal;
    proposal.judge_diversity = match vendors.len() {
        0 => JudgeDiversity::None,
        _ if single => JudgeDiversity::SingleModel,
        1 => JudgeDiversity::SameVendorDiffModel,
        _ => JudgeDiversity::CrossVendor,
    };
    proposal.routes = first_roles(&clis)
        .into_iter()
        .map(|(role, offered)| RouteProposal {
            role: role.to_owned(),
            offering_ids: offered
                .into_iter()
                .map(|(cli, alias, effort)| {
                    Offering::make_id(cli.harness, cli.route, alias, Some(effort))
                })
                .collect(),
        })
        .collect();
    proposal.warnings.retain(|w| {
        !matches!(
            w.key,
            MessageKey::OnboardWarnSameVendorJudge | MessageKey::OnboardWarnSingleJudge
        )
    });
    let warning = match proposal.judge_diversity {
        JudgeDiversity::SameVendorDiffModel => Some(MessageKey::OnboardWarnSameVendorJudge),
        JudgeDiversity::SingleModel => Some(MessageKey::OnboardWarnSingleJudge),
        _ => None,
    };
    if let Some(key) = warning {
        proposal.warnings.push(MessageRef {
            key,
            args: BTreeMap::new(),
            text_args: BTreeMap::new(),
        });
    }
}

/// Write the first control files (§23.1) into the control folder `dir`: the shipped ones
/// ([`init`]) for the CLIs in `found`, with a verifier of another model for every writer where
/// there is one (§8.4). They take effect when the person confirms them (`control_apply`).
/// `false`, and nothing written, when there are routes already.
///
/// # Errors
/// [`InstallError::NoCli`] when what was found cannot fill the roles ([`Found::harnesses`]). Or
/// a file could not be written.
pub fn write_control(dir: &Path, found: &Found) -> Result<bool> {
    if dir.join("routes.toml").symlink_metadata().is_ok() {
        return Ok(false);
    }
    let clis = found.chosen().ok_or(InstallError::NoCli)?;
    let shipped = |file| init::template_text(file).unwrap_or_default();
    let codex = clis.iter().any(|(cli, _)| cli.harness == "codex");
    let mut routes: String = shipped("routes.toml")
        .split_inclusive('\n')
        .filter(|line| !line.starts_with("  { harness = "))
        .filter(|line| !(codex && line.starts_with("  # { harness = \"codex\"")))
        .collect();
    let mut aliases = shipped("aliases.toml").to_owned();
    if !clis.iter().any(|(cli, _)| cli.harness == "agy") {
        aliases = aliases
            .split("\n\n")
            .filter(|part| !part.starts_with("[harness.agy."))
            .collect::<Vec<_>>()
            .join("\n\n");
    }
    let alone = clis.len() == 1;
    let mut fill = || -> Option<()> {
        for (role, offerings) in first_roles(&clis) {
            for (cli, alias, effort) in offerings {
                routes = with_offering(&routes, role, &cli.offering(alias, effort), End::Last)?;
            }
        }
        for (cli, models) in &clis {
            if let Some(m) = models {
                aliases = cli.aliased(std::mem::take(&mut aliases), m, two(models, alone))?;
            }
        }
        Some(())
    };
    fill().ok_or(InstallError::Control)?;
    private_dir(&dir.join("rubrics"))?;
    // Routes last: until they are there, a later run starts over.
    for (file, text) in [
        ("rubrics/default.md", shipped("rubrics/default.md")),
        ("policy.toml", shipped("policy.toml")),
        ("hosts.toml", shipped("hosts.toml")),
        ("aliases.toml", &aliases),
        ("routes.toml", &routes),
    ] {
        init::write_new(&dir.join(file), text).map_err(|_| InstallError::Root)?;
    }
    Ok(true)
}

/// Whether a role of the control folder `dir` names `harness`. `None` when its routes cannot
/// be read: nothing can be offered then.
#[must_use]
pub fn names(dir: &Path, harness: &str) -> Option<bool> {
    let routes: toml::Table =
        toml::from_str(&fs::read_to_string(dir.join("routes.toml")).ok()?).ok()?;
    let roles = routes.get("roles")?.as_table()?;
    let named = |role: &toml::Value| {
        let list = role.get("offerings").and_then(toml::Value::as_array);
        list.into_iter()
            .flatten()
            .any(|o| o.get("harness").and_then(toml::Value::as_str) == Some(harness))
    };
    Some(roles.values().any(named))
}

/// Write the CLIs of `found` that no role names yet into the control files of `dir`, beside
/// those that are there, and give their names. Nothing is applied: the manager shows the
/// change, and the person confirms it there (`control_apply`, §23.3).
///
/// # Errors
/// [`InstallError::Control`] when the files cannot be read or changed.
pub fn add_to_control(dir: &Path, found: &Found) -> Result<Vec<&'static str>> {
    let read = |file| fs::read_to_string(dir.join(file)).map_err(|_| InstallError::Control);
    let (old_routes, old_aliases) = (read("routes.toml")?, read("aliases.toml")?);
    let (mut routes, mut aliases) = (old_routes.clone(), old_aliases.clone());
    let mut added = Vec::new();
    for cli in &CLIS {
        let Some(models) = cli.models(found) else {
            continue;
        };
        if names(dir, cli.harness).ok_or(InstallError::Control)? {
            continue;
        }
        let models = match models {
            Some(models) => models,
            // Claude Code's model, in case its shipped alias is gone from the folder.
            None => shipped_model(cli).ok_or(InstallError::Control)?,
        };
        aliases = cli
            .aliased(aliases, &models, false)
            .ok_or(InstallError::Control)?;
        routes = cli.routed(routes).ok_or(InstallError::Control)?;
        added.push(cli.harness);
    }
    // Aliases first: routes never name one that is not there.
    for (file, old, new) in [
        ("aliases.toml", &old_aliases, &aliases),
        ("routes.toml", &old_routes, &routes),
    ] {
        if old != new {
            super::settings::replace(&dir.join(file), new).map_err(|_| InstallError::Control)?;
        }
    }
    Ok(added)
}

/// The folder a repository row names: the work tree's top for a Git folder, so that every
/// folder in it is one repository, else the folder itself. With it the default branch, unless
/// it cannot be told, as on a detached `HEAD`.
fn source_of(folder: &Path, guard: &FolderGuard) -> Result<(PathBuf, FolderKind, Option<String>)> {
    // How many files changed does not matter here.
    let named = folder.to_str().ok_or(InstallError::FolderRefused)?;
    let info = folder::inspect_within(named, guard, Duration::ZERO);
    let real = folder
        .canonicalize()
        .map_err(|_| InstallError::FolderRefused)?;
    match info.kind {
        FolderKind::Git => {
            let top = folder::toplevel(&real).ok_or(InstallError::FolderRefused)?;
            Ok((top, info.kind, info.default_branch))
        }
        FolderKind::Empty | FolderKind::Plain => Ok((real, info.kind, Some("main".to_owned()))),
        _ => Err(InstallError::FolderRefused),
    }
}

/// The branch a new repository starts from, `branch` when the folder has it.
fn start_branch(source: &Path, kind: FolderKind, branch: Option<String>) -> Result<String> {
    let there = |b: &String| kind != FolderKind::Git || folder::has_branch(source, b);
    branch.filter(there).ok_or_else(|| {
        if folder::has_no_commit(source) {
            InstallError::NoCommit
        } else {
            InstallError::NoBranch
        }
    })
}

/// Whether [`register`] can take `folder` as a new repository. Nothing is made.
///
/// # Errors
/// A refused folder, or a repository without a commit or a branch to start from.
pub fn startable(folder: &Path, guard: &FolderGuard) -> Result<()> {
    let (source, kind, branch) = source_of(folder, guard)?;
    start_branch(&source, kind, branch).map(drop)
}

/// The folder that [`register`] works on for `folder`, which a question about it names: the one
/// of the repository it is known as, else the one a new row would hold. Nothing is made.
///
/// # Errors
/// A refused folder, or a database failure.
pub fn meant(paths: &StatePaths, folder: &Path, guard: &FolderGuard) -> Result<PathBuf> {
    if paths.db().exists()
        && let Some(id) = registered(paths, folder, guard)?
        && let Some(known) = folder_of(paths, &id)?
    {
        return Ok(known);
    }
    source_of(folder, guard).map(|(source, ..)| source)
}

/// The repository already registered for `folder`. It takes no lock, so it also answers
/// while a manager runs.
///
/// # Errors
/// A refused folder, or a database failure.
pub fn registered(
    paths: &StatePaths,
    folder: &Path,
    guard: &FolderGuard,
) -> Result<Option<String>> {
    let (source, kind, _) = source_of(folder, guard)?;
    let conn = orch_store::open_read_only(paths.db())?;
    Ok(find(&conn, &source, kind)?.map(|r| r.id))
}

fn started_from_key(repo_id: &str) -> String {
    format!("repo:{repo_id}:started_from")
}

/// Make the new folder `made` in the plain folder of `repo` its folder (§25.1 `subdir`). Who
/// opens orch in the plain folder again still means this repository ([`find`]).
///
/// # Errors
/// A database failure.
pub(crate) fn move_into(
    conn: &mut Connection,
    repo: &RepoRow,
    made: &str,
    now: f64,
) -> std::result::Result<(), StoreError> {
    orch_store::write(conn, |tx| {
        let set = "UPDATE repos SET source_path = ?1 WHERE id = ?2";
        tx.execute(set, (made, &repo.id))?;
        let from = repo.source_path.as_str().into();
        kv_set(tx, &started_from_key(&repo.id), &from, now)
    })
}

/// The repository whose folder is `source`, or that was made inside the plain folder `source`
/// and is still there.
fn find(
    conn: &Connection,
    source: &Path,
    kind: FolderKind,
) -> std::result::Result<Option<RepoRow>, StoreError> {
    let repos = work::list_repos(conn)?;
    if let Some(at) = repos.iter().find(|r| Path::new(&r.source_path) == source) {
        return Ok(Some(at.clone()));
    }
    if kind != FolderKind::Plain {
        return Ok(None);
    }
    // The last one: a folder is opened as a new project once the one made in it is gone.
    for repo in repos.into_iter().rev() {
        let from = read::kv_get(conn, &started_from_key(&repo.id))?;
        let from = from.as_ref().and_then(|v| v.as_str()).map(Path::new);
        if from == Some(source) && Path::new(&repo.source_path).is_dir() {
            return Ok(Some(repo));
        }
    }
    Ok(None)
}

/// The branch the next goal of `repo` starts from (§25.1), when its folder is a Git repository
/// whose default branch is `seen` now. The row keeps the branch it was registered with, unless
/// that is gone from the folder, or no goal took anything from it yet and none is being planned
/// from it.
///
/// # Errors
/// A database failure.
pub(crate) fn follow_branch(
    conn: &mut Connection,
    repo: &RepoRow,
    seen: &str,
) -> std::result::Result<String, StoreError> {
    let source = Path::new(&repo.source_path);
    let kept = &repo.default_branch;
    // A draft without a text was not started.
    let started = "SELECT EXISTS (SELECT 1 FROM goals \
                   WHERE repo_id = ?1 AND state = 'active' AND prompt <> '')";
    let settled = !folder::lacks_branch(source, kept)
        && (seed::ever_had_main(conn, repo)?
            || conn.query_row(started, [&repo.id], |row| row.get(0))?);
    if settled || kept == seen || !folder::has_branch(source, seen) {
        return Ok(kept.clone());
    }
    orch_store::write(conn, |tx| {
        let set = "UPDATE repos SET default_branch = ?1 WHERE id = ?2";
        tx.execute(set, (seen, &repo.id))?;
        Ok(())
    })?;
    Ok(seen.to_owned())
}

/// Register `folder` (§25.1) and give its repository id, the one it has when it is known.
/// The canonical repository is made empty, with its integrity baseline: `main` comes from
/// the person's branch or the Seed in Screen 2. The person's folder is only read.
///
/// # Errors
/// A refused folder, a repository without a commit or a branch to start from, a running
/// manager, or a database or git failure. No row is left then.
pub fn register(
    paths: &StatePaths,
    folder: &Path,
    guard: &FolderGuard,
    now: f64,
) -> Result<String> {
    let any = register_if(paths, folder, guard, now, |_| true)?;
    any.map_err(|_| InstallError::FolderRefused)
}

/// As [`register`], but only while it works on `shown`, the folder that [`meant`] gave and that
/// a person said yes to. The inner error is the folder it would work on now; nothing is made or
/// changed then.
///
/// # Errors
/// As [`register`].
pub fn register_shown(
    paths: &StatePaths,
    folder: &Path,
    shown: &Path,
    guard: &FolderGuard,
    now: f64,
) -> Result<std::result::Result<String, PathBuf>> {
    register_if(paths, folder, guard, now, |source| source == shown)
}

/// Register the folder that `folder` stands for if it is `agreed`, else give it back. It is
/// looked up once, so that what is agreed is what is registered.
fn register_if(
    paths: &StatePaths,
    folder: &Path,
    guard: &FolderGuard,
    now: f64,
    agreed: impl Fn(&Path) -> bool,
) -> Result<std::result::Result<String, PathBuf>> {
    let (source, kind, branch) = source_of(folder, guard)?;
    let (_lock, mut conn) = runtime::lock_state(paths)?;
    if let Some(repo) = find(&conn, &source, kind)? {
        if !agreed(Path::new(&repo.source_path)) {
            return Ok(Err(repo.source_path.into()));
        }
        if let (FolderKind::Git, Some(branch)) = (kind, &branch) {
            follow_branch(&mut conn, &repo, branch)?;
        }
        return Ok(Ok(repo.id));
    }
    if !agreed(&source) {
        return Ok(Err(source));
    }
    let branch = start_branch(&source, kind, branch)?;
    let source_path = source.to_str().ok_or(InstallError::FolderRefused)?;
    // An id is never given out twice, so what a failure below leaves is never reused.
    let id = orch_store::write(&mut conn, |tx| work::issue_id(tx, IdKind::Repo))?;
    let canonical = paths.root.join("repos").join(format!("{id}.git"));
    let git = Git::new(&paths.root.join("gitconfig"), GitOptions::default())
        .map_err(|_| Error::Invalid("local git unavailable"))?;
    git.init_canonical(&canonical, "main")
        .map_err(Error::from)?;
    let baseline = Canonical::new(git, &canonical)
        .integrity_baseline()
        .map_err(Error::from)?;
    let row = RepoRow {
        id: id.clone(),
        source_path: source_path.to_owned(),
        canonical_path: canonical.to_str().ok_or(InstallError::Root)?.to_owned(),
        default_branch: branch,
        remote_url: None,
        public: None,
    };
    orch_store::write(&mut conn, |tx| {
        work::insert_repo(tx, &row, now)?;
        kv_set(tx, &format!("repo:{id}:integrity"), &baseline, now)
    })?;
    Ok(Ok(id))
}

/// Apply the control files of `dir` when none were applied before: on the first screen
/// Enter is the confirmation (§23.1), later changes ask on a screen (§23.3). `false` when an
/// earlier policy is in force.
///
/// # Errors
/// Control files that are refused or unreadable, a running manager, or a database failure.
pub fn apply_first(paths: &StatePaths, dir: &Path, now: f64) -> Result<bool> {
    let (_lock, mut conn) = runtime::lock_state(paths)?;
    if orch_store::policy::latest_policy_snapshot(&conn)?.is_some() {
        return Ok(false);
    }
    let refused = |e| match e {
        ApplyFailure::Store(e) => InstallError::Manager(Error::Store(e)),
        _ => InstallError::Control,
    };
    let plan = apply::plan(&conn, dir).map_err(refused)?;
    apply::apply(&mut conn, dir, &plan.hash, now).map_err(refused)?;
    Ok(true)
}

/// Whether a full stop holds this installation: one on record, or a request no manager has
/// taken yet. A manager started now would end at once.
///
/// # Errors
/// A database failure.
pub fn fully_stopped(paths: &StatePaths) -> Result<bool> {
    if paths.stop_request().symlink_metadata().is_ok() {
        return Ok(true);
    }
    if !paths.db().exists() {
        return Ok(false);
    }
    let conn = orch_store::open_read_only(paths.db())?;
    if orch_store::user_version(&conn)? == 0 {
        return Ok(false);
    }
    Ok(read::active_stops(&conn)?.iter().any(|s| s.scope == "all"))
}

/// Whether the manager of the background job may start now: the run mode in force is
/// `unattended` and no other manager runs (§19.4). A failure to tell is a no; the job asks
/// again.
#[must_use]
pub fn job_may_run(paths: &StatePaths) -> bool {
    paths.db().exists()
        && orch_store::open_read_only(paths.db())
            .ok()
            .and_then(|conn| super::apply::applied_policy(&conn))
            .is_some_and(|policy| policy.run.mode == orch_contract::RunMode::Unattended)
        && crate::state::ManagerLock::free(&paths.manager_lock())
}

/// Lift the full stop while no manager runs. Only a person may (§11.2): the caller has asked.
///
/// # Errors
/// A running manager, a request that is no file of ours, or a database failure.
pub fn lift_full_stop(paths: &StatePaths, now: f64) -> Result<()> {
    let (_lock, mut conn) = runtime::lock_state(paths)?;
    match paths.stop_request().symlink_metadata() {
        Ok(meta) if meta.is_file() => {
            fs::remove_file(paths.stop_request()).map_err(|_| InstallError::Root)?;
        }
        Ok(_) => return Err(InstallError::Root),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(InstallError::Root),
    }
    orch_store::write(&mut conn, |tx| {
        match crate::control::resume(tx, "all", None, now) {
            // A request that no manager took was never recorded: its file was all there was.
            Ok(_) | Err(crate::control::ControlError::NotFound) => Ok(()),
            Err(_) => Err(orch_store::StoreError::Invalid("cannot lift the full stop")),
        }
    })?;
    Ok(())
}

/// Whether the installation's database is from the earlier Python release. The first manager
/// start upgrades it, and that release cannot open it afterwards: ask the person first.
///
/// # Errors
/// A database failure.
pub fn needs_upgrade(paths: &StatePaths) -> Result<bool> {
    if !paths.db().exists() {
        return Ok(false);
    }
    let conn = orch_store::open_read_only(paths.db())?;
    let version = orch_store::user_version(&conn)?;
    Ok((1..4).contains(&version))
}

/// The person's folder of the repository `id`.
///
/// # Errors
/// A database failure.
pub fn folder_of(paths: &StatePaths, id: &str) -> Result<Option<PathBuf>> {
    let conn = orch_store::open_read_only(paths.db())?;
    Ok(work::get_repo(&conn, id)?.map(|r| PathBuf::from(r.source_path)))
}

/// The folder of another repository than `repo` where an earlier manager left a worker or a
/// merge under way. Only a manager for that folder settles it, so none starts for `repo` before.
///
/// # Errors
/// A database failure.
pub fn unfinished_elsewhere(paths: &StatePaths, repo: Option<&str>) -> Result<Option<PathBuf>> {
    let conn = orch_store::open_read_only(paths.db())?;
    // The database may still be one of the earlier release.
    let left = "SELECT source_path FROM repos r WHERE id <> ?1 AND (EXISTS (SELECT 1 \
                FROM attempts a JOIN cards c ON c.id = a.card_id \
                WHERE c.repo_id = r.id AND a.ended_at IS NULL) OR EXISTS (SELECT 1 \
                FROM merges m WHERE m.repo_id = r.id AND m.status = 'committing')) LIMIT 1";
    let folder = conn.prepare(left).and_then(|mut statement| {
        let mut rows = statement.query([repo.unwrap_or_default()])?;
        rows.next()?.map(|row| row.get::<_, String>(0)).transpose()
    });
    Ok(folder.map_err(StoreError::from)?.map(PathBuf::from))
}

/// The offerings of the policy in force, none before the first apply or without an
/// installation. It takes no lock.
///
/// # Errors
/// A database failure.
pub fn offerings(paths: &StatePaths) -> Result<Vec<Offering>> {
    if !paths.db().exists() {
        return Ok(Vec::new());
    }
    let conn = orch_store::open_read_only(paths.db())?;
    Ok(apply::applied_config(&conn).map_or_else(Vec::new, |c| c.offerings()))
}

/// Whether `row`, the `control_apply` row that a manager shows, or none, tells of the control
/// folder `dir` as it is now. A manager looks at the folder between its steps, so a change shows
/// a little later. What cannot be compared here counts as shown. It takes no lock.
#[must_use]
pub fn shows_control(paths: &StatePaths, dir: &Path, row: Option<&TodoItem>) -> bool {
    // A manager of another version says neither which plan its row shows nor what is refused.
    if row.is_some_and(|r| r.control_apply.is_none() && r.violations.is_none()) {
        return true;
    }
    let Ok(conn) = orch_store::open_read_only(paths.db()) else {
        return true;
    };
    match apply::plan(&conn, dir) {
        Ok(plan) => {
            let shown = row.and_then(|r| r.control_apply.as_ref());
            shown.map(|c| &c.plan_hash) == plan.changed.then_some(&plan.hash)
                && row.is_none_or(|r| r.violations.is_none())
        }
        Err(ApplyFailure::Refused(problems)) => {
            let mut found = apply::refusals(&problems);
            found.truncate(TodoItem::VIOLATIONS_MAX);
            row.and_then(|r| r.violations.as_ref()) == Some(&found)
        }
        Err(_) => true,
    }
}

/// All that the control folder `dir` changes, while its plan is the one of `plan_hash`: a row
/// holds only the first of a long change (§27.1). `None` for another plan or one that cannot be
/// read here. It takes no lock.
#[must_use]
pub fn control_changes(paths: &StatePaths, dir: &Path, plan_hash: &str) -> Option<DisplayText> {
    let conn = orch_store::open_read_only(paths.db()).ok()?;
    let plan = apply::plan(&conn, dir).ok()?;
    let same = plan.changed && plan.hash == plan_hash;
    same.then(|| DisplayText::new(plan.review_text, TextOrigin::Human))
}

/// The report of `orch doctor` (§22.4) for what was `found` on the machine, with the limits
/// seen last and the personal skills under `home`. It is kept for the settings and the
/// skills are scanned again, unless a manager runs: only it writes then. A check makes no
/// installation and upgrades none.
///
/// # Errors
/// A database failure.
pub fn doctor(
    paths: &StatePaths,
    found: DoctorInputs,
    home: Option<&Path>,
    now: f64,
) -> Result<DoctorReport> {
    if !paths.db().exists() {
        return Ok(doctor::doctor_report(found));
    }
    if !needs_upgrade(paths)?
        && let Ok((_lock, mut conn)) = runtime::lock_state(paths)
    {
        return Ok(record_doctor(&mut conn, found, home, now)?);
    }
    let conn = orch_store::open_read_only(paths.db())?;
    let skills = skills::list_catalog(&conn)?;
    Ok(doctor::doctor_report(with_store(
        &conn, found, skills, now,
    )?))
}

/// What the work of the last [`SPENT_DAYS`] days took (§12).
pub struct Spent {
    pub merged_cards: i64,
    /// Tokens of all attempts of those cards, for each of them.
    pub tokens_per_card: Option<f64>,
    pub cache_read_share: Option<f64>,
    /// The share of the tokens that went into work nobody kept.
    pub waste_share: Option<f64>,
}

pub const SPENT_DAYS: u32 = 30;

/// Read what the work took, or `None` before any work was measured.
///
/// # Errors
/// The state cannot be read.
pub fn spent(paths: &StatePaths, now: f64) -> Result<Option<Spent>> {
    if !paths.db().exists() {
        return Ok(None);
    }
    let conn = orch_store::open_read_only(paths.db())?;
    let since = now - f64::from(SPENT_DAYS) * 86_400.0;
    let report = orch_store::slop::report(&conn, Some(since))?;
    Ok((report.total.tokens > 0)
        .then(|| {
            Ok::<_, orch_store::StoreError>(Spent {
                merged_cards: report.merged_cards,
                tokens_per_card: report.tokens_per_merged_card(),
                cache_read_share: orch_store::slop::cache_read_share(&conn, since)?,
                waste_share: report.waste_share(),
            })
        })
        .transpose()?)
}

/// [`doctor`] on the manager's own connection.
pub(super) fn record_doctor(
    conn: &mut orch_store::Connection,
    found: DoctorInputs,
    home: Option<&Path>,
    now: f64,
) -> std::result::Result<DoctorReport, orch_store::StoreError> {
    let skills = match home {
        Some(home) if skills::turned_on(conn) => {
            skills::sync_skills(conn, &skills::default_skill_roots(home), now)?
        }
        _ => skills::list_catalog(conn)?,
    };
    let report = doctor::doctor_report(with_store(conn, found, skills, now)?);
    doctor::save_last_report(conn, &report, now)?;
    Ok(report)
}

fn with_store(
    conn: &orch_store::Connection,
    found: DoctorInputs,
    skills: Vec<PersonalSkill>,
    now: f64,
) -> std::result::Result<DoctorInputs, orch_store::StoreError> {
    let accounts = apply::applied_config(conn).map_or_else(Vec::new, |c| live::accounts(&c));
    Ok(DoctorInputs {
        limits: crate::quota::derive_limit_rows(conn, &accounts, now)?,
        skills,
        ..found
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::apply;
    use crate::uxview::{EngineFacts, TodoVersions, snapshot};
    use orch_contract::TodoKind;
    use std::process::Command;

    type Test = std::result::Result<(), Box<dyn std::error::Error>>;

    struct Place {
        _tmp: tempfile::TempDir,
        base: PathBuf,
        paths: StatePaths,
        config: PathBuf,
        guard: FolderGuard,
    }

    fn place() -> std::result::Result<Place, Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let base = tmp.path().canonicalize()?;
        let paths = StatePaths::new(base.join("state"));
        let config = base.join("config");
        let guard = FolderGuard::new(paths.root.clone(), config.clone(), None);
        Ok(Place {
            _tmp: tmp,
            base,
            paths,
            config,
            guard,
        })
    }

    fn git(dir: &Path, args: &[&str]) {
        let done = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@local"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(done.status.success(), "{args:?}");
    }

    fn rows(paths: &StatePaths) -> usize {
        let conn = orch_store::open_read_only(paths.db()).unwrap();
        work::list_repos(&conn).unwrap().len()
    }

    /// §11.2: `orch stop` holds the installation until a person lifts it, with a manager that
    /// recorded it or without one.
    #[test]
    fn a_full_stop_holds_until_it_is_lifted() -> Test {
        let p = place()?;
        let stopped = || fully_stopped(&p.paths).map_err(|e| format!("{e:?}"));
        assert!(!stopped()?);
        prepare(&p.paths, &p.config).map_err(|e| format!("{e:?}"))?;
        assert!(!stopped()?);
        fs::write(p.paths.stop_request(), "1")?;
        assert!(stopped()?);
        lift_full_stop(&p.paths, 2.0).map_err(|e| format!("{e:?}"))?;
        assert!(!stopped()?);

        let mut conn = orch_store::open(p.paths.db())?;
        orch_store::write(&mut conn, |tx| {
            crate::control::stop(tx, "all", None, 0, 3.0)
                .map(|_| ())
                .map_err(|_| orch_store::StoreError::Invalid("stop"))
        })?;
        assert!(stopped()?);
        lift_full_stop(&p.paths, 4.0).map_err(|e| format!("{e:?}"))?;
        assert!(!stopped()?);
        Ok(())
    }

    #[test]
    fn prepare_makes_private_roots_and_keeps_what_is_there() -> Test {
        let p = place()?;
        prepare(&p.paths, &p.config).map_err(|e| format!("{e:?}"))?;
        for dir in ["", "repos", "cli", "codex-homes", "sockets/human", "logs"] {
            assert_eq!(p.paths.root.join(dir).metadata()?.mode() & 0o777, 0o700);
        }
        assert_eq!(p.config.join("control").metadata()?.mode() & 0o777, 0o700);
        let conn = orch_store::open_read_only(p.paths.db())?;
        assert!(orch_store::user_version(&conn)? >= 4);
        drop(conn);

        fs::write(p.paths.root.join("gitconfig"), "# mine\n")?;
        let logs = p.paths.root.join("logs");
        fs::set_permissions(&logs, fs::Permissions::from_mode(0o755))?;
        prepare(&p.paths, &p.config).map_err(|e| format!("{e:?}"))?;
        assert_eq!(
            fs::read_to_string(p.paths.root.join("gitconfig"))?,
            "# mine\n"
        );
        assert_eq!(logs.metadata()?.mode() & 0o777, 0o700);

        // A link in place of one of our folders is refused, not followed.
        fs::remove_dir(&logs)?;
        std::os::unix::fs::symlink(&p.base, &logs)?;
        assert!(matches!(
            prepare(&p.paths, &p.config),
            Err(InstallError::Root)
        ));
        Ok(())
    }

    fn models(main: &str, second: Option<&str>) -> Option<Models> {
        Some(Models {
            main: main.to_owned(),
            second: second.map(str::to_owned),
        })
    }

    /// The offerings of `role` as `harness.alias`, in the order they are tried.
    fn order(config: &crate::policy::control::ControlConfig, role: &str) -> Vec<String> {
        let name = |o: &Offering| format!("{}.{}", o.harness, o.model_alias);
        config.role(role).iter().map(name).collect()
    }

    /// What the control folder says once the person applied it.
    fn applied(p: &Place) -> crate::policy::control::ControlConfig {
        let dir = p.config.join("control");
        let mut conn = orch_store::open(p.paths.db()).unwrap();
        let plan = apply::plan(&conn, &dir).unwrap();
        apply::apply(&mut conn, &dir, &plan.hash, 100.0).unwrap();
        apply::applied_config(&conn).unwrap()
    }

    /// §27.4: the row of the look before the last edit tells of other files than there are now.
    #[test]
    fn a_control_row_shows_the_files_it_was_made_from() {
        let p = place().unwrap();
        prepare(&p.paths, &p.config).unwrap();
        let dir = p.config.join("control");
        let claude = Found {
            claude: true,
            ..Found::default()
        };
        write_control(&dir, &claude).unwrap();
        applied(&p);
        let conn = orch_store::open_read_only(p.paths.db()).unwrap();
        // What a manager that looks now shows.
        let look = || {
            let mut facts = EngineFacts::new("run-1", 200.0);
            match apply::plan(&conn, &dir) {
                Ok(plan) => facts.note_plan(Some(&plan), 200.0),
                Err(ApplyFailure::Refused(problems)) => {
                    facts.note_refusal(&apply::refusals(&problems), 200.0);
                }
                Err(e) => panic!("{e}"),
            }
            let view = snapshot(&conn, &facts, 200.0, &mut TodoVersions::new()).unwrap();
            let mut rows = view.todo.decide_now.into_iter();
            rows.find(|row| row.kind == TodoKind::ControlApply)
        };
        let policy = dir.join("policy.toml");
        let first = fs::read_to_string(&policy).unwrap();
        let edit = |to: &str| first.replace("human_reserve_pct = 20", to);
        let states = [
            first.clone(),
            edit("human_reserve_pct = 30"),
            edit("human_reserve_pct = 40"),
            edit("human_reserve_pct = 'x'"),
            edit("human_reserve_pct = "),
        ];
        let rows = states.each_ref().map(|text| {
            fs::write(&policy, text).unwrap();
            look()
        });
        for (i, text) in states.iter().enumerate() {
            fs::write(&policy, text).unwrap();
            for (j, row) in rows.iter().enumerate() {
                assert_eq!(
                    shows_control(&p.paths, &dir, row.as_ref()),
                    i == j,
                    "{i} {j}"
                );
            }
        }
        // All of a change is read only from the files that its plan was made from.
        let hash = |row: &Option<TodoItem>| row.as_ref()?.control_apply.clone();
        let [asked, other] = [&rows[1], &rows[2]].map(|row| hash(row).unwrap().plan_hash);
        fs::write(&policy, &states[1]).unwrap();
        let whole = control_changes(&p.paths, &dir, &asked);
        assert_eq!(whole, rows[1].as_ref().unwrap().detail);
        assert_eq!(control_changes(&p.paths, &dir, &other), None);
        // A manager of another version says neither the plan nor what is wrong.
        let mut old = rows[1].clone().unwrap();
        old.control_apply = None;
        assert!(shows_control(&p.paths, &dir, Some(&old)));
    }

    #[test]
    fn first_control_files_name_the_clis_found_and_apply() -> Test {
        let gemini = models("gemini-test", Some("claude-test"));
        let codex = models("codex-test", Some("codex-small"));
        let cases = [
            (true, None, None, vec!["claude"]),
            (true, None, codex.clone(), vec!["claude", "codex"]),
            (false, gemini.clone(), codex.clone(), vec!["agy", "codex"]),
            (true, gemini.clone(), None, vec!["agy", "claude"]),
            (
                true,
                gemini.clone(),
                codex.clone(),
                vec!["agy", "claude", "codex"],
            ),
            (false, gemini, None, vec!["agy"]),
            (false, None, codex, vec!["codex"]),
        ];
        for (claude, agy, codex, want) in cases {
            let p = place()?;
            prepare(&p.paths, &p.config).map_err(|e| format!("{e:?}"))?;
            let dir = p.config.join("control");
            let found = Found { claude, agy, codex };
            assert!(write_control(&dir, &found).map_err(|e| format!("{e:?}"))?);
            let config = applied(&p);
            let mut named: Vec<_> = config.offerings().into_iter().map(|o| o.harness).collect();
            named.sort();
            named.dedup();
            assert_eq!(named, want);
            for role in ["plan", "test", "build", "verify", "chore"] {
                assert!(!config.role(role).is_empty(), "{want:?}: {role}");
            }
            // Each of them can plan when the others have no room left (§4.1).
            let mut planners: Vec<_> = config.role("plan").iter().map(|o| &o.harness).collect();
            planners.sort();
            assert_eq!(planners, want.iter().collect::<Vec<_>>());
            // Every writer has a verifier of another model (§8.4).
            for role in ["test", "build", "chore"] {
                for writer in config.role(role) {
                    let other = |v: &Offering| v.model != writer.model;
                    assert!(config.role("verify").iter().any(other), "{want:?}: {role}");
                }
            }

            fs::write(dir.join("routes.toml"), "# mine\n")?;
            assert!(!write_control(&dir, &found).map_err(|e| format!("{e:?}"))?);
            assert_eq!(fs::read_to_string(dir.join("routes.toml"))?, "# mine\n");
        }
        Ok(())
    }

    /// §23.1: Gemini builds and the Claude model agy can call judges.
    #[test]
    fn agy_alone_judges_with_its_claude_model() -> Test {
        let p = place()?;
        prepare(&p.paths, &p.config).unwrap();
        let found = Found {
            agy: models("gemini-test", Some("claude-test")),
            ..Found::default()
        };
        write_control(&p.config.join("control"), &found).unwrap();
        let config = applied(&p);
        assert_eq!(order(&config, "build"), ["agy.default"]);
        assert_eq!(order(&config, "chore"), ["agy.default"]);
        assert_eq!(order(&config, "verify"), ["agy.judge", "agy.default"]);
        assert_eq!(config.role("verify")[0].model_vendor, "anthropic");
        Ok(())
    }

    fn two_clis() -> serde_json::Result<DetectReport> {
        let scenario = include_str!("../../../orch-mock/scenarios/onboard_two_clis.json");
        let scenario: serde_json::Value = serde_json::from_str(scenario)?;
        serde_json::from_value(scenario["queries"]["detect"].clone())
    }

    /// §34 question 2: one model starts too, with the red warning, and each goal asks before it
    /// judges its own work.
    #[test]
    fn a_single_model_fills_every_role_and_says_so() -> Test {
        let single = |agy, codex| Found {
            claude: false,
            agy,
            codex,
        };
        for found in [
            single(models("gemini-test", None), None),
            single(None, models("codex-test", None)),
        ] {
            let p = place()?;
            prepare(&p.paths, &p.config).unwrap();
            write_control(&p.config.join("control"), &found).unwrap();
            let config = applied(&p);
            for role in ["plan", "test", "build", "verify", "chore"] {
                assert_eq!(config.role(role).len(), 1, "{role}");
            }
            let mut report = two_clis()?;
            propose(&mut report, &found);
            assert_eq!(report.proposal.judge_diversity, JudgeDiversity::SingleModel);
            let warned = report.proposal.warnings.iter().map(|w| w.key);
            assert!(warned.eq([MessageKey::OnboardWarnSingleJudge]));
        }
        Ok(())
    }

    #[test]
    fn nothing_is_written_when_the_clis_cannot_fill_the_roles() -> Test {
        let p = place()?;
        prepare(&p.paths, &p.config).map_err(|e| format!("{e:?}"))?;
        let dir = p.config.join("control");
        for (agy, codex) in [
            (None, None),
            (models("", None), None),
            (None, models("a\"\nb", Some("codex-test"))),
        ] {
            let found = Found {
                claude: false,
                agy,
                codex,
            };
            assert!(found.harnesses().is_empty());
            assert!(matches!(
                write_control(&dir, &found),
                Err(InstallError::NoCli)
            ));
        }
        assert!(!dir.join("aliases.toml").exists());
        Ok(())
    }

    /// A CLI found later is written beside the others for the person to confirm: nothing is
    /// applied, and what they wrote stays.
    #[test]
    fn a_cli_found_later_is_a_change_of_the_control_files_and_no_more() -> Test {
        let p = place()?;
        prepare(&p.paths, &p.config).unwrap();
        let dir = p.config.join("control");
        let claude = Found {
            claude: true,
            ..Found::default()
        };
        write_control(&dir, &claude).unwrap();
        let before = applied(&p);
        // The person's own layout: a comment, and one list on one line.
        let mine = fs::read_to_string(dir.join("routes.toml"))?.replace(
            "[roles.plan]\nofferings = [\n  { harness = \"claude\", route = \"claude_plan\", model = \"default\", effort = \"high\" },\n]",
            "# mine\n[roles.plan]\nofferings = [{ harness = \"claude\", route = \"claude_plan\", model = \"default\", effort = \"high\" }]",
        );
        assert!(mine.contains("# mine"));
        fs::write(dir.join("routes.toml"), &mine)?;
        assert_eq!(names(&dir, "claude"), Some(true));
        assert_eq!(names(&dir, "agy"), Some(false));

        let found = Found {
            claude: true,
            agy: models("gemini-test", Some("claude-test")),
            codex: None,
        };
        assert_eq!(add_to_control(&dir, &found).unwrap(), ["agy"]);
        assert!(add_to_control(&dir, &found).unwrap().is_empty());
        assert!(fs::read_to_string(dir.join("routes.toml"))?.contains("# mine"));
        let conn = orch_store::open(p.paths.db())?;
        let still = apply::applied_config(&conn).ok_or("not applied")?;
        assert_eq!(still.offerings(), before.offerings());
        assert!(apply::plan(&conn, &dir).unwrap().changed);
        drop(conn);

        let config = applied(&p);
        assert_eq!(order(&config, "plan"), ["claude.default", "agy.default"]);
        assert_eq!(order(&config, "test"), ["agy.default", "claude.alt_tier"]);
        assert_eq!(order(&config, "verify")[0], "agy.default");
        assert_eq!(order(&config, "build"), ["claude.default", "agy.default"]);
        Ok(())
    }

    /// §23.1: what the first page shows is what Enter writes, role by role.
    #[test]
    fn the_proposal_shows_what_the_first_control_files_say() -> Test {
        let gemini = models("gemini-test", Some("claude-test"));
        let codex = models("codex-test", None);
        for (found, diversity) in [
            (true, None, None, JudgeDiversity::SameVendorDiffModel),
            (false, gemini.clone(), None, JudgeDiversity::CrossVendor),
            (true, gemini, codex, JudgeDiversity::CrossVendor),
            (
                false,
                models("gemini-test", None),
                None,
                JudgeDiversity::SingleModel,
            ),
            (false, None, None, JudgeDiversity::None),
        ]
        .map(|(claude, agy, codex, diversity)| (Found { claude, agy, codex }, diversity))
        {
            let mut report = two_clis()?;
            propose(&mut report, &found);
            let proposal = &report.proposal;
            assert_eq!(proposal.judge_diversity, diversity);
            let warned = proposal
                .warnings
                .iter()
                .any(|w| w.key == MessageKey::OnboardWarnSameVendorJudge);
            assert_eq!(warned, diversity == JudgeDiversity::SameVendorDiffModel);
            if found.harnesses().is_empty() {
                assert!(proposal.routes.is_empty());
                continue;
            }
            let p = place()?;
            prepare(&p.paths, &p.config).unwrap();
            write_control(&p.config.join("control"), &found).unwrap();
            let config = applied(&p);
            assert_eq!(proposal.routes.len(), 5);
            for route in &proposal.routes {
                let ids: Vec<_> = config.role(&route.role).iter().map(|o| &o.id).collect();
                assert_eq!(ids, route.offering_ids.iter().collect::<Vec<_>>());
            }
            // Left out, a CLI is in neither.
            let less = found.without(&["claude".into()]);
            propose(&mut report, &less);
            let routes = report.proposal.routes.iter();
            let mut ids = routes.flat_map(|r| &r.offering_ids);
            assert!(!ids.any(|id| id.starts_with("claude.")));
        }
        Ok(())
    }

    #[test]
    fn a_login_home_is_private_and_not_taken_from_a_turn() -> Test {
        let p = place()?;
        prepare(&p.paths, &p.config).unwrap();
        for harness in ["agy", "codex"] {
            let held = login_home(&p.paths, harness, 2).unwrap();
            assert_eq!(held.path, p.paths.root.join(format!("{harness}-homes/2")));
            assert_eq!(held.path.metadata()?.permissions().mode() & 0o777, 0o700);
            assert!(matches!(
                login_home(&p.paths, harness, 2),
                Err(InstallError::LoginBusy)
            ));
            drop(held);
            assert!(login_home(&p.paths, harness, 2).is_ok());
        }
        let codex = p.paths.root.join("codex-homes/2");
        assert_eq!(runtime::codex_homes(&p.paths).unwrap(), [codex]);
        assert!(login_home(&p.paths, "agy", 9).is_err());
        Ok(())
    }

    #[test]
    fn a_folder_is_registered_once_and_left_as_it_was() -> Test {
        let p = place()?;
        prepare(&p.paths, &p.config).map_err(|e| format!("{e:?}"))?;
        let repo = p.base.join("work");
        fs::create_dir_all(repo.join("sub"))?;
        git(&repo, &["init", "-q", "-b", "trunk"]);
        assert!(matches!(
            register(&p.paths, &repo, &p.guard, 100.0),
            Err(InstallError::NoCommit)
        ));
        assert_eq!(rows(&p.paths), 0);
        fs::write(repo.join("a.txt"), "a\n")?;
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "one"]);

        assert_eq!(
            registered(&p.paths, &repo, &p.guard).map_err(|e| format!("{e:?}"))?,
            None
        );
        let sub = repo.join("sub");
        let means = |folder| meant(&p.paths, folder, &p.guard).map_err(|e| format!("{e:?}"));
        assert_eq!(means(&sub)?, repo);
        let shown = |shown: &Path| {
            let done = register_shown(&p.paths, &sub, shown, &p.guard, 100.0);
            done.map_err(|e| format!("{e:?}"))
        };
        // The person was shown the folder before it was in a repository.
        assert_eq!(shown(&sub)?, Err(repo.clone()));
        assert_eq!(rows(&p.paths), 0);
        let id = shown(&repo)?.map_err(|other| format!("{other:?}"))?;
        assert_eq!(shown(&repo)?, Ok(id.clone()));
        assert_eq!(shown(&sub)?, Err(repo.clone()));
        // A folder inside it is the same repository.
        for folder in [&repo, &sub] {
            assert_eq!(means(folder)?, repo);
            assert_eq!(
                register(&p.paths, folder, &p.guard, 101.0).map_err(|e| format!("{e:?}"))?,
                id
            );
            assert_eq!(
                registered(&p.paths, folder, &p.guard).map_err(|e| format!("{e:?}"))?,
                Some(id.clone())
            );
        }
        let conn = orch_store::open_read_only(p.paths.db())?;
        let row = work::get_repo(&conn, &id)?.ok_or("no row")?;
        assert_eq!(Path::new(&row.source_path), repo);
        assert_eq!(row.default_branch, "trunk");
        assert!(orch_store::read::kv_get(&conn, &format!("repo:{id}:integrity"))?.is_some());
        let canonical = Path::new(&row.canonical_path);
        assert_eq!(canonical.metadata()?.mode() & 0o777, 0o700);
        // On a detached `HEAD`, as in a rebase, no default branch can be told.
        git(&repo, &["checkout", "-q", "--detach"]);
        assert_eq!(
            registered(&p.paths, &repo, &p.guard).map_err(|e| format!("{e:?}"))?,
            Some(id.clone())
        );
        assert_eq!(
            register(&p.paths, &repo, &p.guard, 102.0).map_err(|e| format!("{e:?}"))?,
            id
        );
        assert_eq!(rows(&p.paths), 1);
        Ok(())
    }

    /// `git clone -b develop` leaves the remote's default branch without a local one.
    #[test]
    fn a_clone_without_the_remotes_default_branch_starts_from_its_own() -> Test {
        let p = place()?;
        prepare(&p.paths, &p.config).map_err(|e| format!("{e:?}"))?;
        let origin = p.base.join("origin");
        fs::create_dir(&origin)?;
        git(&origin, &["init", "-q", "-b", "main"]);
        git(&origin, &["commit", "-q", "--allow-empty", "-m", "one"]);
        git(&origin, &["branch", "develop"]);
        git(&p.base, &["clone", "-q", "-b", "develop", "origin", "work"]);
        let repo = p.base.join("work");
        let id = register(&p.paths, &repo, &p.guard, 100.0).map_err(|e| format!("{e:?}"))?;
        let conn = orch_store::open_read_only(p.paths.db())?;
        let row = work::get_repo(&conn, &id)?.ok_or("no row")?;
        assert_eq!(row.default_branch, "develop");

        // One with commits and no branch at all is not told to make its first commit.
        git(&p.base, &["clone", "-q", "origin", "tag"]);
        let tag = p.base.join("tag");
        git(&tag, &["checkout", "-q", "--detach"]);
        git(&tag, &["branch", "-q", "-D", "main"]);
        assert!(matches!(
            register(&p.paths, &tag, &p.guard, 100.0),
            Err(InstallError::NoBranch)
        ));
        assert_eq!(rows(&p.paths), 1);
        Ok(())
    }

    /// A manager that died left a worker, then a merge, in another folder.
    #[test]
    fn what_a_dead_manager_left_in_another_folder_names_that_folder() -> Test {
        let p = place()?;
        prepare(&p.paths, &p.config).map_err(|e| format!("{e:?}"))?;
        let [a, b] = ["a", "b"].map(|name| p.base.join(name));
        let mut ids = Vec::new();
        for folder in [&a, &b] {
            fs::create_dir(folder)?;
            let id = register(&p.paths, folder, &p.guard, 100.0);
            ids.push(id.map_err(|e| format!("{e:?}"))?);
        }
        let left =
            |repo: Option<&str>| unfinished_elsewhere(&p.paths, repo).map_err(|e| format!("{e:?}"));
        let set = |sql: &str| -> Test {
            let (_lock, conn) = runtime::lock_state(&p.paths)?;
            conn.execute_batch(&sql.replace("?1", &format!("'{}'", ids[0])))?;
            Ok(())
        };
        assert_eq!(left(Some(&ids[1]))?, None);
        set(
            "INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, \
             updated_at) VALUES ('G1', ?1, 'x', 'active', '[]', 1, 1);
             INSERT INTO lineages (id, repo_id, owns_paths, test_ids, created_at, updated_at) \
             VALUES ('L1', ?1, '[]', '[]', 1, 1);
             INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
             created_at, updated_at) VALUES ('C1', 'G1', ?1, 'L1', 'x', 'feature', '{}', \
             'running', 1, 1);
             INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, \
             base_sha, start_tree, started_at) VALUES ('A1', 'C1', 'L1', 'worker', 'o', 'h', \
             'b', 't', 1);",
        )?;
        assert_eq!(left(Some(&ids[1]))?, Some(a.clone()));
        assert_eq!(left(None)?, Some(a.clone()), "a folder not registered yet");
        assert_eq!(left(Some(&ids[0]))?, None, "its own manager settles it");
        set("UPDATE attempts SET ended_at = 2")?;
        assert_eq!(left(Some(&ids[1]))?, None);
        set(
            "INSERT INTO merges (id, repo_id, card_id, status, enqueued_at, updated_at) \
             VALUES ('M1', ?1, 'C1', 'committing', 1, 1)",
        )?;
        assert_eq!(left(Some(&ids[1]))?, Some(a));
        Ok(())
    }

    /// A folder may get its repository, or another default branch, after orch first saw it.
    #[test]
    fn a_known_folder_follows_its_branch_until_a_goal_took_it() -> Test {
        let p = place()?;
        prepare(&p.paths, &p.config).map_err(|e| format!("{e:?}"))?;
        let repo = p.base.join("work");
        fs::create_dir(&repo)?;
        let branch = || -> std::result::Result<RepoRow, Box<dyn std::error::Error>> {
            let id = register(&p.paths, &repo, &p.guard, 100.0).map_err(|e| format!("{e:?}"))?;
            let conn = orch_store::open_read_only(p.paths.db())?;
            Ok(work::get_repo(&conn, &id)?.ok_or("no row")?)
        };
        assert_eq!(branch()?.default_branch, "main", "an empty folder");
        git(&repo, &["init", "-q", "-b", "trunk"]);
        assert_eq!(branch()?.default_branch, "main", "trunk has no commit");
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
        assert_eq!(branch()?.default_branch, "trunk");
        git(&repo, &["checkout", "-q", "-b", "side"]);
        assert_eq!(branch()?.default_branch, "side", "no goal took trunk");
        git(&repo, &["checkout", "-q", "trunk"]);
        let row = branch()?;
        assert_eq!(row.default_branch, "trunk");
        // Now one did, and the person is on another branch.
        git(&repo, &["push", "-q", &row.canonical_path, "trunk:main"]);
        git(&repo, &["checkout", "-q", "side"]);
        assert_eq!(branch()?.default_branch, "trunk");
        crate::phase0::git::testing::end_with("refs/heads/trunk^{commit}", 128);
        let unknown = branch();
        crate::phase0::git::testing::leave_unanswered(None);
        assert_eq!(unknown?.default_branch, "trunk", "nobody said it is gone");
        git(&repo, &["branch", "-q", "-D", "trunk"]);
        assert_eq!(branch()?.default_branch, "side", "trunk is gone");
        assert_eq!(rows(&p.paths), 1);
        Ok(())
    }

    /// The person renamed the branch, left an alias, and renamed it once more.
    #[test]
    fn a_known_folder_does_not_keep_an_alias_of_a_branch_that_is_gone() -> Test {
        let p = place()?;
        prepare(&p.paths, &p.config).map_err(|e| format!("{e:?}"))?;
        let repo = p.base.join("work");
        fs::create_dir(&repo)?;
        let branch = || -> std::result::Result<RepoRow, Box<dyn std::error::Error>> {
            let id = register(&p.paths, &repo, &p.guard, 100.0).map_err(|e| format!("{e:?}"))?;
            let conn = orch_store::open_read_only(p.paths.db())?;
            Ok(work::get_repo(&conn, &id)?.ok_or("no row")?)
        };
        git(&repo, &["init", "-q", "-b", "master"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let row = branch()?;
        git(&repo, &["push", "-q", &row.canonical_path, "master:main"]);
        git(&repo, &["branch", "-m", "master", "main"]);
        let alias = ["symbolic-ref", "refs/heads/master", "refs/heads/main"];
        git(&repo, &alias);
        assert_eq!(branch()?.default_branch, "master", "the alias is good");
        // What the alias leads to is there, and git cannot read it.
        let main = repo.join(".git/refs/heads/main");
        let sound = fs::read(&main)?;
        git(&repo, &["checkout", "-q", "-b", "trunk"]);
        fs::write(&main, "junk\n")?;
        assert_eq!(branch()?.default_branch, "master", "nobody said it is gone");
        fs::write(&main, sound)?;
        git(&repo, &["branch", "-q", "-D", "main"]);
        assert_eq!(branch()?.default_branch, "trunk", "the alias leads nowhere");
        Ok(())
    }

    /// A canonical `main` that is gone is no sign that no goal took anything yet (§7.1).
    #[test]
    fn a_known_folder_keeps_its_branch_while_the_main_a_goal_made_is_gone() -> Test {
        let p = place()?;
        prepare(&p.paths, &p.config).map_err(|e| format!("{e:?}"))?;
        let repo = p.base.join("work");
        fs::create_dir(&repo)?;
        git(&repo, &["init", "-q", "-b", "trunk"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let open = || register(&p.paths, &repo, &p.guard, 100.0).map_err(|e| format!("{e:?}"));
        let id = open()?;
        {
            let (_lock, mut conn) = runtime::lock_state(&p.paths)?;
            let took = [Some("a".repeat(40))];
            orch_store::write(&mut conn, |tx| seed::remember_main(tx, &id, &took, 1.0))?;
        }
        git(&repo, &["checkout", "-q", "-b", "side"]);
        open()?;
        let conn = orch_store::open_read_only(p.paths.db())?;
        let row = work::get_repo(&conn, &id)?.ok_or("no row")?;
        assert_eq!(row.default_branch, "trunk");
        Ok(())
    }

    /// The person does other work on another branch while a design waits for them.
    #[test]
    fn a_known_folder_keeps_the_branch_a_waiting_goal_is_planned_from() -> Test {
        let p = place()?;
        prepare(&p.paths, &p.config).map_err(|e| format!("{e:?}"))?;
        let repo = p.base.join("work");
        fs::create_dir(&repo)?;
        git(&repo, &["init", "-q", "-b", "trunk"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let open = || register(&p.paths, &repo, &p.guard, 100.0).map_err(|e| format!("{e:?}"));
        let id = open()?;
        let set = |sql: &str| -> Test {
            let (_lock, conn) = runtime::lock_state(&p.paths)?;
            conn.execute(sql, [&id])?;
            Ok(())
        };
        let branch = || -> std::result::Result<String, Box<dyn std::error::Error>> {
            open()?;
            let conn = orch_store::open_read_only(p.paths.db())?;
            Ok(work::get_repo(&conn, &id)?.ok_or("no row")?.default_branch)
        };
        git(&repo, &["checkout", "-q", "-b", "side"]);
        set(
            "INSERT INTO goals (id, repo_id, prompt, state, phase, allowed_effects, created_at, \
             updated_at) VALUES ('G1', ?1, 'add search', 'active', 'blueprint', '[]', 1, 1)",
        )?;
        assert_eq!(branch()?, "trunk", "G1 was planned from it");
        set("UPDATE goals SET prompt = '' WHERE repo_id = ?1")?;
        assert_eq!(branch()?, "side", "a draft was not started yet");
        git(&repo, &["checkout", "-q", "trunk"]);
        set("UPDATE goals SET prompt = 'x', state = 'cancelled' WHERE repo_id = ?1")?;
        assert_eq!(branch()?, "trunk", "nothing waits any more");
        Ok(())
    }

    /// §25.1 `subdir`: the person goes back to the folder they started in, not to the new one.
    #[test]
    fn a_folder_whose_project_is_a_new_folder_in_it_still_opens_that_project() -> Test {
        let p = place()?;
        prepare(&p.paths, &p.config).map_err(|e| format!("{e:?}"))?;
        let notes = p.base.join("notes");
        let made = notes.join("orch-project");
        fs::create_dir_all(&made)?;
        fs::write(notes.join("a.txt"), "a\n")?;
        let id = register(&p.paths, &notes, &p.guard, 100.0).map_err(|e| format!("{e:?}"))?;
        {
            let (_lock, mut conn) = runtime::lock_state(&p.paths)?;
            let repo = work::get_repo(&conn, &id)?.ok_or("no row")?;
            move_into(&mut conn, &repo, made.to_str().ok_or("no path")?, 101.0)?;
        }
        let known = |folder: &Path| registered(&p.paths, folder, &p.guard);
        for folder in [&notes, &made] {
            let found = known(folder).map_err(|e| format!("{e:?}"))?;
            assert_eq!(found.as_deref(), Some(id.as_str()), "{folder:?}");
            let again = register(&p.paths, folder, &p.guard, 102.0);
            assert_eq!(again.map_err(|e| format!("{e:?}"))?, id);
        }
        assert_eq!(rows(&p.paths), 1);
        // The new folder is gone: the old one can be opened as a project of its own.
        fs::remove_dir(&made)?;
        assert_eq!(known(&notes).map_err(|e| format!("{e:?}"))?, None);
        let next = register(&p.paths, &notes, &p.guard, 103.0).map_err(|e| format!("{e:?}"))?;
        assert_ne!(next, id);
        // That one got a new folder as well: it is the one to go on with, also when there is a
        // folder at the first place again.
        let second = notes.join("orch-project-2");
        fs::create_dir(&second)?;
        {
            let (_lock, mut conn) = runtime::lock_state(&p.paths)?;
            let repo = work::get_repo(&conn, &next)?.ok_or("no row")?;
            move_into(&mut conn, &repo, second.to_str().ok_or("no path")?, 104.0)?;
        }
        fs::create_dir(&made)?;
        let found = known(&notes).map_err(|e| format!("{e:?}"))?;
        assert_eq!(found, Some(next));
        Ok(())
    }

    #[test]
    fn a_refused_folder_leaves_nothing_and_an_empty_one_is_taken() -> Test {
        let p = place()?;
        prepare(&p.paths, &p.config).map_err(|e| format!("{e:?}"))?;
        for folder in [&p.paths.root, &p.base, &p.base.join("missing")] {
            assert!(matches!(
                register(&p.paths, folder, &p.guard, 100.0),
                Err(InstallError::FolderRefused)
            ));
        }
        assert_eq!(rows(&p.paths), 0);
        assert_eq!(fs::read_dir(p.paths.root.join("repos"))?.count(), 0);

        let empty = p.base.join("empty");
        fs::create_dir(&empty)?;
        register(&p.paths, &empty, &p.guard, 100.0).map_err(|e| format!("{e:?}"))?;
        assert_eq!(rows(&p.paths), 1);
        assert_eq!(fs::read_dir(&empty)?.count(), 0);
        Ok(())
    }

    #[test]
    fn the_skill_folders_are_read_unless_the_person_turned_skills_off() -> Test {
        for (policy, found) in [("", 1), ("[skills]\nauto_scan = false\n", 0)] {
            let p = place()?;
            prepare(&p.paths, &p.config).unwrap();
            let dir = p.config.join("control");
            let claude = Found {
                claude: true,
                ..Found::default()
            };
            write_control(&dir, &claude).unwrap();
            fs::write(dir.join("policy.toml"), policy)?;
            assert!(apply_first(&p.paths, &dir, 2.0).unwrap());
            let skill = p.base.join("home/.claude/skills/mine");
            fs::create_dir_all(&skill)?;
            fs::write(skill.join("SKILL.md"), "Write short sentences.")?;
            let home = p.base.join("home");
            let report = doctor(&p.paths, machine(), Some(&home), 6.0).unwrap();
            assert_eq!(report.skills.len(), found, "{policy}");
        }
        Ok(())
    }

    fn machine() -> DoctorInputs {
        serde_json::from_value::<DoctorReport>(serde_json::json!({
            "at": 5.0, "clis": [], "git_ok": true, "limits": [], "skills": [],
            "docker": {"installed": false, "running": false, "version": null, "memory_gib": null},
            "idle_rules": [], "findings": [],
        }))
        .map(|r| DoctorInputs {
            at: r.at,
            clis: r.clis,
            docker: r.docker,
            git_ok: r.git_ok,
            loose_secret_accounts: Vec::new(),
            limits: r.limits,
            skills: r.skills,
            idle_rules: r.idle_rules,
        })
        .unwrap()
    }

    #[test]
    fn the_first_control_files_apply_once_and_doctor_shows_their_accounts() -> Test {
        let p = place()?;
        prepare(&p.paths, &p.config).unwrap();
        let dir = p.config.join("control");
        assert!(offerings(&p.paths).unwrap().is_empty());
        assert!(matches!(
            apply_first(&p.paths, &dir, 1.0),
            Err(InstallError::Control)
        ));
        let claude = Found {
            claude: true,
            ..Found::default()
        };
        write_control(&dir, &claude).unwrap();
        assert!(apply_first(&p.paths, &dir, 2.0).unwrap());
        assert!(!offerings(&p.paths).unwrap().is_empty());
        // A later change is not the first screen's to confirm.
        fs::write(dir.join("policy.toml"), "[ui]\nlocale = \"en\"\n")?;
        assert!(!apply_first(&p.paths, &dir, 3.0).unwrap());

        let report = doctor(&p.paths, machine(), None, 6.0).unwrap();
        let accounts: Vec<_> = report.limits.iter().map(|l| l.account.as_str()).collect();
        assert_eq!(accounts, ["anthropic:subscription"]);
        let conn = orch_store::open_read_only(p.paths.db())?;
        assert_eq!(doctor::load_last_report(&conn)?, Some(report));

        // No check upgrades an older installation, or makes one.
        let old = StatePaths::new(p.base.join("old"));
        private_dir(&old.root).unwrap();
        doctor(&old, machine(), None, 6.0).unwrap();
        assert!(!old.db().exists());
        orch_store::migrate_to(&mut orch_store::open(old.db())?, 3)?;
        assert!(needs_upgrade(&old).unwrap());
        doctor(&old, machine(), None, 6.0).unwrap();
        assert!(needs_upgrade(&old).unwrap());

        // A running manager is the only writer: the report is made, not kept.
        let _manager = runtime::lock_state(&p.paths).unwrap();
        let shown = doctor(
            &p.paths,
            DoctorInputs {
                at: 7.0,
                ..machine()
            },
            None,
            7.0,
        )
        .unwrap();
        assert_eq!(shown.at, 7.0);
        assert_eq!(doctor::load_last_report(&conn)?.map(|r| r.at), Some(5.0));
        Ok(())
    }
}
