//! Bind proof_open to the screenshot the person selected (§27.5, §31 I5).
use super::{EngineLink, LinkError};
use orch_client::EngineClient;
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionResponse, ActionResult, ActionStatus, Expect,
    ProofBundle, ProofKind,
    ids::{Kind, parse_id},
};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

/// The absolute path the application computed for the selected screenshot, issued only after
/// the engine's reply matched it byte for byte. Only `proof_open` creates one:
///
/// ```compile_fail,E0423
/// use orch_tui::link::VerifiedProofPath;
/// let forged = VerifiedProofPath(std::path::PathBuf::from("/tmp/other.png"));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedProofPath(PathBuf);

impl VerifiedProofPath {
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

/// What a viewer may act on. The raw engine reply is not exposed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProofOpen {
    File(VerifiedProofPath),
    /// The engine answered `Stale` or `Rejected`, so there is no path to open.
    NotOpened(ActionStatus),
}

impl<C: EngineClient> EngineLink<C> {
    /// Supply the application's state directory independently of the bundle and reply.
    /// Send only the ID. The engine checks the file on disk. This method never launches
    /// a viewer, so the same result can serve a remote terminal.
    pub fn proof_open(
        &mut self,
        request_id: String,
        state_dir: &Path,
        bundle: &ProofBundle,
        artifact_id: &str,
    ) -> Result<ProofOpen, LinkError> {
        let seq = self.snapshot().ok_or(LinkError::Offline)?.seq;
        let file = selected_file(bundle, artifact_id).ok_or(LinkError::InvalidAction)?;
        if !state_dir.is_absolute()
            || state_dir.components().any(|c| c == Component::ParentDir)
            || state_dir
                .to_str()
                .is_none_or(|s| s.chars().any(char::is_control))
        {
            return Err(LinkError::InvalidAction);
        }
        // Normalize only the caller's root. Never clean up a malformed engine path.
        let root: PathBuf = state_dir.components().collect();
        let expected = root.join(file);
        let reply = self.act_checked(
            &ActionRequest {
                request_id,
                action: ActionKind::ProofOpen,
                item_id: None,
                target: None,
                params: ActionParams::ProofOpen {
                    artifact_id: artifact_id.into(),
                },
                expect: Expect {
                    snapshot_seq: Some(seq),
                    item_version: None,
                    blueprint: None,
                    merge_id: None,
                },
            },
            None,
            Some(&expected),
        )?;
        // `matches_file` passed: `Done` named exactly `expected`; the rest carried no result.
        Ok(match reply.status {
            ActionStatus::Done => ProofOpen::File(VerifiedProofPath(expected)),
            status => ProofOpen::NotOpened(status),
        })
    }
}

fn selected_file<'a>(bundle: &'a ProofBundle, id: &str) -> Option<&'a str> {
    parse_id(&bundle.goal_id, Some(Kind::Goal)).ok()?;
    let mut matches = bundle.artifacts.iter().filter(|a| a.artifact_id == id);
    let artifact = matches.next()?;
    if id.trim().is_empty()
        || id.chars().any(char::is_control)
        || matches.next().is_some()
        || artifact.kind != ProofKind::Screenshot
        || bundle.sha.trim().is_empty()
        || artifact.sha != bundle.sha
    {
        return None;
    }
    let file = artifact.file.as_deref()?;
    let (goal, relative) = file.strip_prefix("proofs/")?.split_once('/')?;
    (goal == bundle.goal_id
        && relative
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
        && !file.chars().any(char::is_control)
        && (file.ends_with(".png") || file.ends_with(".jpg")))
    .then_some(file)
}

pub(super) fn matches_file(reply: &ActionResponse, expected: &Path) -> bool {
    match (reply.status, &reply.result) {
        (ActionStatus::Done, Some(ActionResult::ProofFilePath { path })) => {
            // Path equality would silently normalize embedded "/./" and repeated slashes.
            reply.error.is_none() && OsStr::new(path) == expected.as_os_str()
        }
        (ActionStatus::Stale | ActionStatus::Rejected, None) => true,
        _ => false,
    }
}
