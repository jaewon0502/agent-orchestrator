//! The small CLI paths of DESIGN §§11.2 and 22.4. No terminal initialization,
//! manager startup, model selection or write access to the database.
mod ancestry;
mod sentence;
mod status;
mod stop;
#[cfg(test)]
mod tests;

pub use sentence::{GoalError, query, release, standing, submit_goal};
pub use status::{StatusReport, status};
pub use stop::{StopOutcome, act, stop};

use crate::{ClientError, local};
use std::{
    env, io,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

fn invalid() -> ClientError {
    ClientError::Protocol("invalid local manager state".into())
}

fn now() -> Result<f64, ClientError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .map_err(|_| invalid())
}

/// Resolve the same installation as the manager, without creating it.
///
/// # Errors
/// An invalid override, unavailable working directory or missing state root.
/// A leading `~` requires a known home. Named homes must be expanded by the caller.
pub fn state_root() -> Result<PathBuf, ClientError> {
    let get = |name: &str| match env::var(name) {
        Ok(s) if !s.is_empty() => Ok(Some(s)),
        Ok(_) | Err(env::VarError::NotPresent) => Ok(None),
        Err(_) => Err(invalid()),
    };
    resolve(
        get("ORCH_STATE_HOME")?.as_deref(),
        get("HOME")?.as_deref(),
        &env::current_dir().map_err(|_| invalid())?,
    )
}

fn resolve(
    override_: Option<&str>,
    home: Option<&str>,
    cwd: &Path,
) -> Result<PathBuf, ClientError> {
    let path = match (override_, home) {
        (None, Some(home)) => Path::new(home).join(".local/state/agent-orchestrator"),
        (None, None) => return Err(invalid()),
        (Some("~"), Some(home)) => PathBuf::from(home),
        (Some(path), Some(home)) if path.starts_with("~/") => {
            PathBuf::from(format!("{home}{}", &path[1..]))
        }
        // Never leave a stop request under a literal, unresolved home in cwd.
        (Some(path), _) if path.starts_with('~') => return Err(invalid()),
        (Some(path), _) => PathBuf::from(path),
    };
    Ok(cwd.join(path))
}

/// The human socket under an installation's state root.
#[must_use]
pub fn human_socket(root: &Path) -> PathBuf {
    root.join("sockets/human/orch.sock")
}

// The manager owns these directories and the socket. Reject redirection and
// non-socket collisions, even if connect would report "connection refused".
fn endpoint_exists(root: &Path) -> Result<bool, ClientError> {
    if !root.is_absolute() {
        return Err(invalid());
    }
    let socket = human_socket(root);
    for dir in [root, &root.join("sockets"), &root.join("sockets/human")] {
        match dir.symlink_metadata() {
            Ok(m) if local::private(&m, true) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            _ => return Err(invalid()),
        }
    }
    match socket.symlink_metadata() {
        Ok(m) if m.file_type().is_socket() && m.uid() == rustix::process::getuid().as_raw() => {
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        _ => Err(invalid()),
    }
}
