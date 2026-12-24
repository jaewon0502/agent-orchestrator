//! What the first run makes before a manager can start (DESIGN.md §23.1, §25.1; Python
//! reference `src/orch/control/init.py` and the import in `src/orch/manager/ops.py`): the
//! private state and configuration folders, the database, the first control files for the
//! CLIs that were found, and the row and empty canonical repository of the person's folder.
//!
//! Nothing here overwrites a file, and a folder Screen 0 refuses leaves nothing behind.

use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use orch_contract::{DoctorReport, FolderKind, PersonalSkill};
use orch_store::read;
use orch_store::work::{self, RepoRow};
use orch_store::write::{IdKind, kv_set};

use super::apply::{self, ApplyFailure};
use super::{Error, live, runtime};
use crate::gitops::{Canonical, Git, GitOptions};
use crate::phase0::folder::{self, FolderGuard};
use crate::policy::init;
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
    /// The repository's default branch has no commit to start from.
    NoCommit,
    /// None of the CLIs found can fill the roles.
    NoCli,
    /// The control files are refused or cannot be read.
    Control,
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

/// The CLIs the first control files may name. Claude Code takes its tier names as model
/// names; the others need the name of a model their login can call.
#[derive(Clone, Debug, Default)]
pub struct Found {
    pub claude: bool,
    pub agy_model: Option<String>,
    pub codex_model: Option<String>,
}

/// Write the first control files (§23.1) into the control folder `dir`: the shipped ones
/// ([`init`]) without the CLIs that are not in `found`, and with a verifier of another model
/// for every writer (§8.4). They take effect when the person confirms them
/// (`control_apply`). `false`, and nothing written, when there are routes already.
///
/// # Errors
/// [`InstallError::NoCli`] when what was found cannot fill the roles: Claude Code has two
/// models and is enough alone, agy and Codex name one model each and need another CLI. Or a
/// file could not be written.
pub fn write_control(dir: &Path, found: &Found) -> Result<bool> {
    let name = |model: &Option<String>| {
        model
            .clone()
            .filter(|m| !m.is_empty() && !m.contains(['"', '\\']) && !m.contains(char::is_control))
    };
    if dir.join("routes.toml").symlink_metadata().is_ok() {
        return Ok(false);
    }
    let (agy, codex) = (name(&found.agy_model), name(&found.codex_model));
    if !found.claude && (agy.is_none() || codex.is_none()) {
        return Err(InstallError::NoCli);
    }
    let shipped = |file| init::template_text(file).unwrap_or_default();
    let mut routes: String = shipped("routes.toml")
        .split_inclusive('\n')
        .filter(|line| {
            (found.claude || !line.starts_with("  { harness = \"claude\""))
                && (agy.is_some() || !line.starts_with("  { harness = \"agy\""))
        })
        .collect();
    let mut aliases = match &agy {
        Some(model) => shipped("aliases.toml").replacen(
            "model = \"\"\nvendor = \"google\"",
            &format!("model = \"{model}\"\nvendor = \"google\""),
            1,
        ),
        None => shipped("aliases.toml")
            .split("\n\n")
            .filter(|part| !part.starts_with("[harness.agy."))
            .collect::<Vec<_>>()
            .join("\n\n"),
    };
    let verify = "[roles.verify]\nofferings = [\n";
    if codex.is_none() && agy.is_none() {
        let line = "  { harness = \"claude\", route = \"claude_plan\", model = \"default\", effort = \"high\" },\n";
        routes = routes.replacen(verify, &format!("{verify}{line}"), 1);
    }
    if let Some(model) = &codex {
        let line = "  { harness = \"codex\", route = \"codex_chatgpt\", model = \"writer\", effort = \"high\" },\n";
        routes = routes.replacen(verify, &format!("{verify}{line}"), 1);
        routes = routes.replacen(
            "  # { harness = \"codex\", route = \"codex_chatgpt\"",
            "  { harness = \"codex\", route = \"codex_chatgpt\"",
            1,
        );
        aliases = aliases.replacen(
            "# [harness.codex.writer]\n# model = \"\"\n# vendor = \"openai\"",
            &format!("[harness.codex.writer]\nmodel = \"{model}\"\nvendor = \"openai\""),
            1,
        );
    }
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

/// The folder a repository row names: the work tree's top for a Git folder, so that every
/// folder in it is one repository, else the folder itself.
fn source_of(folder: &Path, guard: &FolderGuard) -> Result<(PathBuf, FolderKind, String)> {
    let info = folder::inspect(folder.to_str().ok_or(InstallError::FolderRefused)?, guard);
    let real = folder
        .canonicalize()
        .map_err(|_| InstallError::FolderRefused)?;
    match info.kind {
        FolderKind::Git => {
            let top = folder::toplevel(&real).ok_or(InstallError::FolderRefused)?;
            let branch = info.default_branch.ok_or(InstallError::NoCommit)?;
            Ok((top, info.kind, branch))
        }
        FolderKind::Empty | FolderKind::Plain => Ok((real, info.kind, "main".to_owned())),
        _ => Err(InstallError::FolderRefused),
    }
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
    let (source, ..) = source_of(folder, guard)?;
    let conn = orch_store::open_read_only(paths.db())?;
    Ok(find(&conn, &source)?)
}

fn find(
    conn: &orch_store::Connection,
    source: &Path,
) -> std::result::Result<Option<String>, orch_store::StoreError> {
    Ok(work::list_repos(conn)?
        .into_iter()
        .find(|r| Path::new(&r.source_path) == source)
        .map(|r| r.id))
}

/// Register `folder` (§25.1) and give its repository id, the one it has when it is known.
/// The canonical repository is made empty, with its integrity baseline: `main` comes from
/// the person's branch or the Seed in Screen 2. The person's folder is only read.
///
/// # Errors
/// A refused folder, a repository without a commit, a running manager, or a database or git
/// failure. No row is left then.
pub fn register(
    paths: &StatePaths,
    folder: &Path,
    guard: &FolderGuard,
    now: f64,
) -> Result<String> {
    let (source, kind, branch) = source_of(folder, guard)?;
    let (_lock, mut conn) = runtime::lock_state(paths)?;
    if let Some(id) = find(&conn, &source)? {
        return Ok(id);
    }
    if kind == FolderKind::Git && !folder::has_branch(&source, &branch) {
        return Err(InstallError::NoCommit);
    }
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
    Ok(id)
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
        crate::control::resume(tx, "all", None, now)
            .map(|_| ())
            .map_err(|_| orch_store::StoreError::Invalid("cannot lift the full stop"))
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
        Some(home) => skills::sync_skills(conn, &skills::default_skill_roots(home), now)?,
        None => skills::list_catalog(conn)?,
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
        for dir in ["", "repos", "cli", "sockets/human", "logs"] {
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

    #[test]
    fn first_control_files_name_the_clis_found_and_apply() -> Test {
        let model = |name: &str| Some(name.to_owned());
        let cases = [
            (true, None, None, vec!["claude"]),
            (true, None, model("codex-test"), vec!["claude", "codex"]),
            (
                false,
                model("gemini-test"),
                model("codex-test"),
                vec!["agy", "codex"],
            ),
            (true, model("gemini-test"), None, vec!["agy", "claude"]),
            (
                true,
                model("gemini-test"),
                model("codex-test"),
                vec!["agy", "claude", "codex"],
            ),
        ];
        for (claude, agy_model, codex_model, want) in cases {
            let p = place()?;
            prepare(&p.paths, &p.config).map_err(|e| format!("{e:?}"))?;
            let dir = p.config.join("control");
            let found = Found {
                claude,
                agy_model,
                codex_model,
            };
            assert!(write_control(&dir, &found).map_err(|e| format!("{e:?}"))?);
            let mut conn = orch_store::open(p.paths.db())?;
            let plan = apply::plan(&conn, &dir).map_err(|e| format!("{want:?}: {e:?}"))?;
            apply::apply(&mut conn, &dir, &plan.hash, 100.0).map_err(|e| format!("{e:?}"))?;
            let config = apply::applied_config(&conn).ok_or("not applied")?;
            let mut named: Vec<_> = config.offerings().into_iter().map(|o| o.harness).collect();
            named.sort();
            named.dedup();
            assert_eq!(named, want);
            for role in ["plan", "test", "build", "verify", "chore"] {
                assert!(!config.role(role).is_empty(), "{want:?}: {role}");
            }

            fs::write(dir.join("routes.toml"), "# mine\n")?;
            assert!(!write_control(&dir, &found).map_err(|e| format!("{e:?}"))?);
            assert_eq!(fs::read_to_string(dir.join("routes.toml"))?, "# mine\n");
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
            (Some("gemini-test"), None),
            (Some("gemini-test"), Some("a\"\nb")),
        ] {
            let found = Found {
                claude: false,
                agy_model: agy.map(str::to_owned),
                codex_model: codex.map(str::to_owned),
            };
            assert!(matches!(
                write_control(&dir, &found),
                Err(InstallError::NoCli)
            ));
        }
        assert!(!dir.join("aliases.toml").exists());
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
        let id = register(&p.paths, &repo, &p.guard, 100.0).map_err(|e| format!("{e:?}"))?;
        // A folder inside it is the same repository.
        for folder in [&repo, &repo.join("sub")] {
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
        assert_eq!(rows(&p.paths), 1);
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
