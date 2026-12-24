//! Emergency stop. An explicit answer always wins, including a refusal.
//! A pending file requests a future stop and is never proof of completion.
use super::{ancestry, endpoint_exists, human_socket, invalid, now};
use crate::{ClientError, local, socket};
use orch_contract::{ActionParams, ActionRequest, ActionResponse, Expect, TodoItem};
use rustix::{
    fs::{AtFlags, FileType, Mode, OFlags, open, openat, statat},
    io::Errno,
};
use std::{
    fs::{DirBuilder, File},
    io::{ErrorKind, Read, Write},
    os::unix::fs::DirBuilderExt,
    path::Path,
};

#[derive(Debug)]
pub enum StopOutcome {
    /// Inspect the action status: accepted is pending and done is confirmed.
    Answered(Box<ActionResponse>),
    /// No reply. A new stop-request file was left for the manager.
    Requested,
    /// No reply. An existing request was preserved.
    AlreadyRequested,
    /// Nothing was ever installed here, so there is nothing to stop and nothing was left.
    Nothing,
}

/// Ask the manager for one global stop (DESIGN §§2.1, 11.2).
///
/// # Errors
/// A permission or protocol error, unsupported state path, or inability to
/// leave a durable request. A rejected action is returned as an answer.
pub fn stop(root: &Path) -> Result<StopOutcome, ClientError> {
    request(root, ancestry::check, now)
}

pub(super) fn request(
    root: &Path,
    check: impl FnOnce() -> Result<(), ClientError>,
    clock: impl FnOnce() -> Result<f64, ClientError>,
) -> Result<StopOutcome, ClientError> {
    let all = ActionParams::Stop {
        scope: "all".into(),
        target: None,
    };
    match act(root, all, None) {
        Ok(reply) => return Ok(StopOutcome::Answered(Box::new(reply))),
        // The server could not service the request, or its answer is in another version. Retain
        // the checked, durable stop path without treating a refusal as a missing reply.
        Err(ClientError::Offline(_) | ClientError::ServerInternal | ClientError::Incompatible) => {}
        Err(other) => return Err(other),
    }
    check()?;
    let db = root.join("orch.db").symlink_metadata();
    if db.is_err_and(|e| e.kind() == ErrorKind::NotFound) {
        return Ok(StopOutcome::Nothing);
    }
    leave_request(root, clock()?)
}

/// Send one action on a connection of its own, without the lease of a screen (DESIGN §§11.2,
/// 18.1). `row` is the to-do row it answers: the manager refuses it once that row has changed.
/// It is sent once, so an error can mean that it was done and only the answer was lost.
///
/// # Errors
/// No manager, a permission or protocol error. A rejected action is returned as an answer.
pub fn act(
    root: &Path,
    params: ActionParams,
    row: Option<&TodoItem>,
) -> Result<ActionResponse, ClientError> {
    if !endpoint_exists(root)? {
        return Err(ClientError::Offline("manager unavailable".into()));
    }
    let expect = Expect {
        snapshot_seq: None,
        item_version: row.map(|r| r.version),
        blueprint: None,
        merge_id: None,
    };
    let item = row.map(|r| r.item_id.clone());
    let target = row.and_then(|r| r.target.clone());
    let request = ActionRequest::new(request_id()?, params, item, target, expect);
    socket::act(&human_socket(root), &request)
}

// UUIDv4 hex (DESIGN §27.5). The transport id is a different field.
fn request_id() -> Result<String, ClientError> {
    let mut bytes = [0_u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|_| ClientError::Offline("cannot allocate a request id".into()))?;
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

fn leave_request(root: &Path, at: f64) -> Result<StopOutcome, ClientError> {
    const NAME: &str = "stop-request";
    let failed = || ClientError::Offline("cannot persist a stop request".into());
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)
        .map_err(|_| failed())?;
    let flags = OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir = File::from(
        open(
            root,
            flags | OFlags::DIRECTORY | OFlags::RDONLY,
            Mode::empty(),
        )
        .map_err(|_| failed())?,
    );
    if !local::private(&dir.metadata().map_err(|_| failed())?, true) {
        return Err(invalid());
    }
    // A resident may consume a previous request between openat and statat.
    // Retry a vanished name once, without ever opening an existing file.
    for _ in 0..2 {
        match openat(
            &dir,
            NAME,
            flags | OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(fd) => {
                let mut file = File::from(fd);
                writeln!(file, "stop {at:.0}")
                    .and_then(|()| file.sync_all())
                    .and_then(|()| dir.sync_all())
                    .map_err(|_| failed())?;
                return Ok(StopOutcome::Requested);
            }
            Err(Errno::EXIST) => match statat(&dir, NAME, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st)
                    if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
                        && st.st_uid == rustix::process::getuid().as_raw()
                        && st.st_nlink == 1 =>
                {
                    return Ok(StopOutcome::AlreadyRequested);
                }
                Err(Errno::NOENT) => continue,
                _ => return Err(invalid()),
            },
            Err(_) => return Err(failed()),
        }
    }
    Err(failed())
}
