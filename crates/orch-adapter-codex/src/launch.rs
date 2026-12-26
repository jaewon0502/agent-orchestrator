//! One manager-provisioned ChatGPT login per active CLI (DESIGN.md §6.3, §7.2, §17.6).
use crate::{Failure, worker};
use rustix::fs::{
    AtFlags, Mode, OFlags, RenameFlags, open, openat, renameat_with, statat, unlinkat,
};
use rustix::io::Errno;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    ReadOnly,
    WorkspaceWrite,
}

impl Role {
    pub(crate) fn sandbox(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
        }
    }
}

/// Paths come from the manager, never from model text. The login directory must already
/// exist, be private, and be dedicated to orch. The adapter never reads credential files.
pub struct LaunchSpec<'a> {
    pub executable: &'a Path,
    pub workdir: &'a Path,
    pub login_home: &'a Path,
    pub role: Role,
    pub model: &'a str,
    pub effort: &'a str,
}

pub(crate) const GUIDANCE: [&str; 2] = ["AGENTS.md", "AGENTS.override.md"];
pub(crate) const CONFIG: &str = r#"forced_login_method = "chatgpt"
cli_auth_credentials_store = "file"
model_provider = "openai"
service_tier = "default"
approval_policy = "never"
web_search = "disabled"
mcp_servers = {}

[shell_environment_policy]
inherit = "none"
set = { PATH = "/usr/bin:/bin:/usr/sbin:/sbin" }
"#;

pub(crate) enum Admission<'a> {
    Standalone(Option<LoginLease>),
    /// An answer to a schema. `role` is the only one its entry point runs as.
    Structured {
        lease: LoginLease,
        schema: &'a str,
        role: Role,
    },
}

pub(crate) struct Prepared<'a> {
    pub spec: &'a LaunchSpec<'a>,
    pub login: PathBuf,
    executable: PathBuf,
    workdir: PathBuf,
    executable_meta: fs::Metadata,
    workdir_meta: fs::Metadata,
    sandbox_home: TempDir,
    schema: Option<String>,
    lease: LoginLease,
}

/// A single managed login directory, held from admission through child cleanup.
/// Move it into `LaunchSpec::run_reserved` or drop it to cancel admission.
#[must_use]
pub struct LoginLease(File);

impl LoginLease {
    /// Reserve the registered (device, inode) without waiting, writing settings
    /// or starting a CLI. An occupied seat is the only retryable alternative.
    pub fn try_reserve(login: &Path, expected: (u64, u64)) -> Result<Self, Failure> {
        if !login.is_absolute() {
            return Err(Failure::InvalidHome);
        }
        let resolved = login.canonicalize().map_err(|_| Failure::InvalidHome)?;
        protect_personal_home(&resolved)?;
        let file = File::from(
            open(
                login,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| Failure::InvalidHome)?,
        );
        let meta = file.metadata().map_err(|_| Failure::InvalidHome)?;
        if !private(&meta) || (meta.dev(), meta.ino()) != expected {
            return Err(Failure::InvalidHome);
        }
        file.try_lock().map_err(|e| match e {
            std::fs::TryLockError::WouldBlock => Failure::HomeBusy,
            _ => Failure::InvalidHome,
        })?;
        let lease = Self(file);
        lease.check(login)?;
        Ok(lease)
    }

    fn check(&self, login: &Path) -> Result<(), Failure> {
        let locked = self.0.metadata().map_err(|_| Failure::InvalidHome)?;
        let current = login.symlink_metadata().map_err(|_| Failure::InvalidHome)?;
        if !current.is_dir()
            || !private(&current)
            || (current.dev(), current.ino()) != (locked.dev(), locked.ino())
        {
            return Err(Failure::InvalidHome);
        }

        // A managed seat must not inject guidance from a previous session.
        for name in GUIDANCE {
            match login.join(name).symlink_metadata() {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ => return Err(Failure::InvalidHome),
            }
        }

        // Two separately locked directories must never share a rotating credential file.
        // The CLI owns its contents and decides whether an empty home needs a login.
        match login.join("auth.json").symlink_metadata() {
            Ok(meta) if meta.is_file() && meta.uid() == locked.uid() && meta.nlink() == 1 => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(Failure::InvalidHome),
        }
    }
}

impl Drop for LoginLease {
    fn drop(&mut self) {
        // A concurrent fork can briefly retain the open file description until exec.
        // Release the lock on our own schedule, even when that descriptor is still open.
        let _ = self.0.unlock();
    }
}

fn private(meta: &fs::Metadata) -> bool {
    meta.uid() == rustix::process::getuid().as_raw() && meta.mode() & 0o077 == 0
}

/// The person's own Codex homes: `$HOME`, `$HOME/.codex` and the manager's own
/// `$CODEX_HOME`. Without a known home directory nothing can be ruled out, so `None`.
fn personal_homes(home: Option<PathBuf>, codex_home: Option<OsString>) -> Option<Vec<PathBuf>> {
    let home = home.filter(|h| h.is_absolute())?;
    let mut homes = vec![home.join(".codex"), home];
    if let Some(codex) = codex_home.filter(|v| !v.is_empty()) {
        homes.push(std::path::absolute(codex).ok()?);
    }
    Some(homes)
}

fn is_personal_home(login: &Path, homes: &[PathBuf]) -> bool {
    homes
        .iter()
        .any(|path| path == login || path.canonicalize().is_ok_and(|target| target == login))
}

fn protect_personal_home(login: &Path) -> Result<(), Failure> {
    let homes = personal_homes(std::env::home_dir(), std::env::var_os("CODEX_HOME"))
        .ok_or(Failure::InvalidLaunch)?;
    if is_personal_home(login, &homes) {
        return Err(Failure::InvalidLaunch);
    }
    Ok(())
}

pub(crate) fn valid_options(model: &str, effort: &str) -> bool {
    !model.is_empty()
        && !model.starts_with('-')
        && model.len() <= 160
        && model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
        && matches!(
            effort,
            "none" | "minimal" | "low" | "medium" | "high" | "xhigh"
        )
}

pub(crate) fn worker_args(role: Role, model: &str, effort: &str) -> Vec<String> {
    let mut args = [
        "exec",
        "--json",
        "--strict-config",
        "--color",
        "never",
        "--sandbox",
        role.sandbox(),
        "--model",
        model,
        "-c",
    ]
    .map(String::from)
    .to_vec();
    args.push(format!("model_reasoning_effort=\"{effort}\""));
    if matches!(role, Role::ReadOnly) {
        args.push("--skip-git-repo-check".into());
    }
    // Only stdin carries the prompt. Rollout evidence requires a persistent session.
    args.push("-".into());
    args
}

pub(crate) const FIXED_ENV: [(&str, &str); 4] = [
    ("PATH", "/usr/bin:/bin:/usr/sbin:/sbin"),
    ("LANG", "en_US.UTF-8"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_TERMINAL_PROMPT", "0"),
];

/// Stage a complete private file and publish it without replacing any existing entry.
/// All names are relative to the locked directory, even if a parent is renamed.
fn install_config(
    dir: &File,
    write: impl FnOnce(&mut File) -> std::io::Result<()>,
) -> Result<(), Failure> {
    let name = "config.toml";
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => return Ok(()), // check_config validates the existing entry.
        Err(Errno::NOENT) => {}
        Err(_) => return Err(Failure::InvalidHome),
    }
    let mut nonce = [0; 8];
    File::open("/dev/urandom")
        .and_then(|mut rng| rng.read_exact(&mut nonce))
        .map_err(|_| Failure::Io)?;
    let temp = format!(".config.toml.{:016x}", u64::from_ne_bytes(nonce));
    let mut file = File::from(
        openat(
            dir,
            temp.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|_| Failure::InvalidHome)?,
    );
    let result = match write(&mut file) {
        Ok(()) => match renameat_with(dir, temp.as_str(), dir, name, RenameFlags::NOREPLACE) {
            Ok(()) => return Ok(()),
            Err(Errno::EXIST) => Ok(()),
            Err(_) => Err(Failure::InvalidHome),
        },
        Err(_) => Err(Failure::Io),
    };
    unlinkat(dir, temp.as_str(), AtFlags::empty()).map_err(|_| Failure::Io)?;
    result
}

// TMPDIR can be a relative path or a link into a protected directory.
// Check the resolved parent before creating either per-run directory.
fn worker_tempdir(parent: &Path, login: &Path, workdir: &Path) -> Result<TempDir, Failure> {
    let root = parent.canonicalize().map_err(|_| Failure::Io)?;
    if root.starts_with(login) || root.starts_with(workdir) || root.to_str().is_none() {
        return Err(Failure::InvalidLaunch);
    }
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(root)
        .map_err(|_| Failure::Io)
}

impl<'a> LaunchSpec<'a> {
    pub(crate) fn prepare(&'a self) -> Result<Prepared<'a>, Failure> {
        self.prepare_with_lease(Admission::Standalone(None))
    }

    pub(crate) fn prepare_with_lease(
        &'a self,
        admission: Admission<'_>,
    ) -> Result<Prepared<'a>, Failure> {
        let (reservation, schema) = match admission {
            Admission::Standalone(lease) => (lease, None),
            Admission::Structured {
                lease,
                schema,
                role,
            } => {
                if self.role != role {
                    return Err(Failure::InvalidLaunch);
                }
                let text = worker::schema_text(schema).ok_or(Failure::InvalidLaunch)?;
                (Some(lease), Some(text))
            }
        };
        if !self.executable.is_absolute()
            || !self.login_home.is_absolute()
            || !self.workdir.is_absolute()
            || !valid_options(self.model, self.effort)
        {
            return Err(Failure::InvalidLaunch);
        }
        let login = self
            .login_home
            .canonicalize()
            .map_err(|_| Failure::InvalidHome)?;
        let workdir = self
            .workdir
            .canonicalize()
            .map_err(|_| Failure::InvalidLaunch)?;
        let executable = self
            .executable
            .canonicalize()
            .map_err(|_| Failure::InvalidLaunch)?;
        let workdir_meta = workdir
            .symlink_metadata()
            .map_err(|_| Failure::InvalidLaunch)?;
        let executable_meta = executable
            .symlink_metadata()
            .map_err(|_| Failure::InvalidLaunch)?;
        if !workdir_meta.is_dir()
            || !executable_meta.is_file()
            || !login.is_dir()
            || login.starts_with(&workdir)
            || workdir.starts_with(&login)
            || self.login_home.is_symlink()
            || executable.starts_with(&workdir)
            || executable.starts_with(&login)
        {
            return Err(Failure::InvalidLaunch);
        }
        let lease = if let Some(lease) = reservation {
            // The directory or its contents may have changed since admission.
            protect_personal_home(&login)?;
            lease.check(&login)?;
            lease
        } else {
            let meta = login.symlink_metadata().map_err(|_| Failure::InvalidHome)?;
            LoginLease::try_reserve(&login, (meta.dev(), meta.ino()))?
        };
        let sandbox_home = if schema.is_some() {
            worker_tempdir(&std::env::temp_dir(), &login, &workdir)?
        } else {
            tempfile::tempdir().map_err(|_| Failure::Io)?
        };
        let launch = Prepared {
            spec: self,
            login,
            executable,
            workdir,
            executable_meta,
            workdir_meta,
            sandbox_home,
            schema,
            lease,
        };
        launch.ensure_config()?;
        Ok(launch)
    }
}

impl Prepared<'_> {
    fn ensure_config(&self) -> Result<(), Failure> {
        install_config(&self.lease.0, |file| file.write_all(CONFIG.as_bytes()))?;
        self.check_launch()
    }

    /// A canonical path can still be replaced between the login probe and exec.
    /// Directory contents may change normally, but the directory itself must match.
    pub fn check_launch(&self) -> Result<(), Failure> {
        self.check_config()?;
        let program = self
            .executable
            .symlink_metadata()
            .map_err(|_| Failure::Drift)?;
        let work = self
            .workdir
            .symlink_metadata()
            .map_err(|_| Failure::Drift)?;
        let identity = |m: &fs::Metadata| (m.dev(), m.ino());
        let revision = |m: &fs::Metadata| (identity(m), m.len(), m.mtime(), m.mtime_nsec());
        if !program.is_file()
            || !work.is_dir()
            || revision(&program) != revision(&self.executable_meta)
            || identity(&work) != identity(&self.workdir_meta)
        {
            return Err(Failure::Drift);
        }
        Ok(())
    }

    /// Never replace the user's settings, follow a link, or accept MCP/profile additions.
    pub fn check_config(&self) -> Result<(), Failure> {
        self.lease.check(&self.login).map_err(|_| Failure::Drift)?;
        let file = File::from(
            openat(
                &self.lease.0,
                "config.toml",
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| Failure::Drift)?,
        );
        let meta = file.metadata().map_err(|_| Failure::Drift)?;
        let mut content = Vec::new();
        if !meta.is_file()
            || !private(&meta)
            || meta.nlink() != 1
            || file
                .take(CONFIG.len() as u64 + 1)
                .read_to_end(&mut content)
                .is_err()
            || content != CONFIG.as_bytes()
        {
            return Err(Failure::Drift);
        }
        Ok(())
    }

    fn command(&self) -> Command {
        // The program link can change between the login probe and the worker.
        let mut cmd = Command::new(&self.executable);
        cmd.current_dir(&self.workdir)
            .process_group(0)
            .env_clear()
            .env("HOME", self.sandbox_home.path())
            .env("TMPDIR", self.sandbox_home.path())
            .env("CODEX_HOME", &self.login)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .envs(FIXED_ENV);
        cmd
    }

    pub fn status(&self) -> Command {
        let mut cmd = self.command();
        cmd.current_dir(self.sandbox_home.path())
            .args(["login", "status"]);
        cmd
    }

    /// Stage any schema only after the probe, in a sibling of the temporary
    /// home. The caller keeps the directory guard until the worker is reaped.
    pub fn worker(&self) -> Result<(Command, Option<TempDir>), Failure> {
        let mut cmd = self.command();
        let Some(schema) = &self.schema else {
            cmd.args(worker::exec_args(
                self.spec.role,
                self.spec.model,
                self.spec.effort,
                None,
            ));
            return Ok((cmd, None));
        };
        let root = self
            .sandbox_home
            .path()
            .parent()
            .ok_or(Failure::InvalidLaunch)?;
        let dir = worker_tempdir(root, &self.login, &self.workdir)?;
        let path = dir.path().join(worker::SCHEMA_FILE);
        let name = path.to_str().ok_or(Failure::InvalidLaunch)?;
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|_| Failure::Io)?;
        file.write_all(schema.as_bytes()).map_err(|_| Failure::Io)?;
        cmd.args(worker::exec_args(
            self.spec.role,
            self.spec.model,
            self.spec.effort,
            Some(name),
        ));
        Ok((cmd, Some(dir)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn worker_scratch_rejects_aliases_into_the_login_and_checkout() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().canonicalize().unwrap();
        let login = parent.join("seat");
        let work = parent.join("work");
        for protected in [&login, &work] {
            let nested = protected.join("nested");
            fs::create_dir_all(&nested).unwrap();
            let link = protected.with_extension("link");
            symlink(&nested, &link).unwrap();
            for path in [protected, &nested, &link] {
                assert!(matches!(
                    worker_tempdir(path, &login, &work),
                    Err(Failure::InvalidLaunch)
                ));
            }
            assert_eq!(fs::read_dir(nested).unwrap().count(), 0);
        }
    }

    #[test]
    fn credential_metadata_excludes_aliases_and_non_files_but_allows_login_rotation() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path().join("seat");
        fs::create_dir(&login).unwrap();
        fs::set_permissions(&login, fs::Permissions::from_mode(0o700)).unwrap();
        let lease = LoginLease(File::open(&login).unwrap());
        lease.0.try_lock().unwrap();
        let auth = login.join("auth.json");
        let other = root.path().join("other");
        assert_eq!(lease.check(&login), Ok(()));
        File::create_new(&other).unwrap();
        symlink(&other, &auth).unwrap();
        assert_eq!(lease.check(&login), Err(Failure::InvalidHome));
        fs::remove_file(&auth).unwrap();
        fs::hard_link(&other, &auth).unwrap();
        assert_eq!(lease.check(&login), Err(Failure::InvalidHome));
        fs::remove_file(&auth).unwrap();
        fs::create_dir(&auth).unwrap();
        assert_eq!(lease.check(&login), Err(Failure::InvalidHome));
        fs::remove_dir(&auth).unwrap();
        File::create_new(&auth).unwrap();
        assert_eq!(lease.check(&login), Ok(()));
        fs::rename(&other, &auth).unwrap();
        assert_eq!(lease.check(&login), Ok(()));
    }

    #[test]
    fn replacing_the_locked_directory_invalidates_the_probe_even_with_identical_config() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path().join("seat");
        let work = root.path().join("work");
        let program = root.path().join("synthetic-worker");
        fs::create_dir(&login).unwrap();
        fs::set_permissions(&login, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(&work).unwrap();
        File::create_new(&program).unwrap();
        let spec = LaunchSpec {
            executable: &program,
            workdir: &work,
            login_home: &login,
            role: Role::ReadOnly,
            model: "test-model",
            effort: "high",
        };
        let original = spec.prepare().unwrap();
        fs::rename(&login, root.path().join("old-seat")).unwrap();
        fs::create_dir(&login).unwrap();
        fs::set_permissions(&login, fs::Permissions::from_mode(0o700)).unwrap();
        let replacement = spec.prepare().unwrap();
        assert_eq!(replacement.check_config(), Ok(()));
        assert_eq!(original.check_config(), Err(Failure::Drift));
    }

    #[test]
    fn a_duplicate_descriptor_cannot_delay_the_next_login_lease() {
        let home = tempfile::tempdir().unwrap();
        let file = File::open(home.path()).unwrap();
        file.try_lock().unwrap();
        let inherited = file.try_clone().unwrap();
        let lease = LoginLease(file);
        let next = File::open(home.path()).unwrap();
        assert!(matches!(
            next.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(lease);
        next.try_lock().unwrap();
        drop(inherited);
    }

    #[test]
    fn personal_home_and_default_codex_home_are_protected_through_aliases() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("user");
        let alias = root.path().join("alias");
        let personal = root.path().join("personal");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&personal).unwrap();
        symlink(&home, &alias).unwrap();
        symlink(&personal, home.join(".codex")).unwrap();
        let homes = personal_homes(Some(alias.clone()), None).unwrap();
        assert!(is_personal_home(&home.canonicalize().unwrap(), &homes));
        assert!(is_personal_home(&personal.canonicalize().unwrap(), &homes));
        assert!(!is_personal_home(
            &root.path().canonicalize().unwrap(),
            &homes
        ));
    }

    #[test]
    fn the_managers_own_codex_home_is_protected_and_an_unknown_home_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("user");
        let own = root.path().join("own-codex");
        let alias = root.path().join("own-alias");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&own).unwrap();
        symlink(&own, &alias).unwrap();
        let own = own.canonicalize().unwrap();
        let without = personal_homes(Some(home.clone()), None).unwrap();
        assert!(!is_personal_home(&own, &without));
        for codex_home in [own.clone(), alias] {
            let homes = personal_homes(Some(home.clone()), Some(codex_home.into())).unwrap();
            assert!(is_personal_home(&own, &homes));
        }
        // An empty variable is the same as an unset one.
        let empty = personal_homes(Some(home.clone()), Some(OsString::new())).unwrap();
        assert_eq!(empty.len(), 2);
        assert!(personal_homes(None, None).is_none());
        assert!(personal_homes(Some(PathBuf::from("relative")), None).is_none());
    }

    #[test]
    fn a_failed_settings_write_leaves_no_partial_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let locked = File::open(dir.path()).unwrap();
        let failing = |file: &mut File| {
            file.write_all(&CONFIG.as_bytes()[..10])?;
            Err(std::io::Error::other("disk full"))
        };
        assert_eq!(install_config(&locked, failing), Err(Failure::Io));
        assert!(!config.exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        // The next attempt installs the complete, private file.
        let write = |file: &mut File| file.write_all(CONFIG.as_bytes());
        assert_eq!(install_config(&locked, write), Ok(()));
        assert_eq!(fs::read(&config).unwrap(), CONFIG.as_bytes());
        let meta = config.symlink_metadata().unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(meta.nlink(), 1);
        // An existing file is never replaced.
        fs::write(&config, "# person's settings").unwrap();
        assert_eq!(install_config(&locked, write), Ok(()));
        assert_eq!(fs::read(&config).unwrap(), b"# person's settings");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn installing_settings_stays_inside_the_reserved_directory_during_a_swap() {
        let root = tempfile::tempdir().unwrap();
        let login = root.path().join("seat");
        let moved = root.path().join("moved");
        fs::create_dir(&login).unwrap();
        fs::set_permissions(&login, fs::Permissions::from_mode(0o700)).unwrap();
        let meta = login.metadata().unwrap();
        let lease = LoginLease::try_reserve(&login, (meta.dev(), meta.ino())).unwrap();
        install_config(&lease.0, |file| {
            fs::rename(&login, &moved)?;
            fs::create_dir(&login)?;
            file.write_all(CONFIG.as_bytes())
        })
        .unwrap();
        assert_eq!(lease.check(&login), Err(Failure::InvalidHome));
        assert_eq!(fs::read_dir(&login).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&moved).unwrap().count(), 1);
        assert_eq!(
            fs::read(moved.join("config.toml")).unwrap(),
            CONFIG.as_bytes()
        );
    }

    #[test]
    fn a_competing_config_wins_without_being_overwritten_or_leaving_a_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let locked = File::open(dir.path()).unwrap();
        let config = dir.path().join("config.toml");
        install_config(&locked, |file| {
            file.write_all(CONFIG.as_bytes())?;
            assert!(!config.exists());
            fs::write(&config, b"settings from another writer")
        })
        .unwrap();
        assert_eq!(fs::read(config).unwrap(), b"settings from another writer");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn changing_a_program_link_cannot_redirect_the_worker_after_the_probe() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        let login = root.path().join("seat");
        let program = root.path().join("synthetic-worker");
        let link = root.path().join("link");
        fs::create_dir(&work).unwrap();
        fs::create_dir(&login).unwrap();
        fs::set_permissions(&login, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&program, "").unwrap();
        symlink(&program, &link).unwrap();
        let spec = LaunchSpec {
            executable: &link,
            workdir: &work,
            login_home: &login,
            role: Role::ReadOnly,
            model: "test-model",
            effort: "high",
        };
        let launch = spec.prepare().unwrap();
        let expected = program.canonicalize().unwrap();
        assert_eq!(launch.status().get_program(), expected.as_os_str());
        fs::remove_file(&link).unwrap();
        let replacement = work.join("replacement");
        fs::write(&replacement, "").unwrap();
        symlink(replacement, &link).unwrap();
        let (cmd, schema) = launch.worker().unwrap();
        assert!(schema.is_none());
        assert_eq!(cmd.get_program(), expected.as_os_str());
    }

    #[test]
    fn every_turn_starts_without_connectors_and_memories() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        let login = root.path().join("seat");
        let program = root.path().join("synthetic-worker");
        fs::create_dir(&work).unwrap();
        fs::create_dir(&login).unwrap();
        fs::set_permissions(&login, fs::Permissions::from_mode(0o700)).unwrap();
        File::create_new(&program).unwrap();
        for role in [Role::ReadOnly, Role::WorkspaceWrite] {
            let spec = LaunchSpec {
                executable: &program,
                workdir: &work,
                login_home: &login,
                role,
                model: "test-model",
                effort: "high",
            };
            for schema in [None, Some("{}")] {
                let admission = match schema {
                    None => Admission::Standalone(None),
                    Some(schema) => {
                        let meta = login.metadata().unwrap();
                        let lease = LoginLease::try_reserve(&login, (meta.dev(), meta.ino()));
                        Admission::Structured {
                            lease: lease.unwrap(),
                            schema,
                            role,
                        }
                    }
                };
                let launch = spec.prepare_with_lease(admission).unwrap();
                let (cmd, _dir) = launch.worker().unwrap();
                let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
                let off: Vec<_> = args
                    .windows(2)
                    .filter(|pair| pair[0] == "--disable")
                    .map(|pair| pair[1])
                    .collect();
                assert_eq!(off, ["apps", "memories"], "{schema:?}");
                assert_eq!(args.last(), Some(&"-"));
            }
        }
    }
}
