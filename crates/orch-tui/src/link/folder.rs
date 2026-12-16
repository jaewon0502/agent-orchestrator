//! Screen 0 asks the engine to classify the folder before starting a goal (§25.1).
use super::{EngineLink, LinkError};
use orch_client::EngineClient;
use orch_contract::{FolderInfo, FolderKind};
use serde_json::json;

impl<C: EngineClient> EngineLink<C> {
    /// Keep paths and raw server replies out of diagnostics.
    pub fn folder(&mut self, path: &str) -> Result<FolderInfo, LinkError> {
        if path.trim().is_empty() || path.contains('\0') {
            return Err(LinkError::InvalidAction);
        }
        // The resident engine may have a different working directory (§27.5).
        let absolute = std::path::absolute(path).map_err(|_| LinkError::InvalidAction)?;
        let path = absolute.to_str().ok_or(LinkError::InvalidAction)?;
        let reply = self.query("folder", &json!({ "path": path }))?;
        match serde_json::from_value::<FolderInfo>(reply) {
            Ok(info) if info.dirty_files.is_none_or(|n| n >= 0) => Ok(info),
            _ => {
                self.disconnect();
                Err(LinkError::Protocol)
            }
        }
    }

    /// Recheck the current folder at submission. A preview may already be stale.
    pub(super) fn check_start_folder(&mut self, folder_choice: &str) -> Result<(), LinkError> {
        match (self.folder(".")?.kind, folder_choice) {
            (FolderKind::Empty | FolderKind::Git, "here")
            | (FolderKind::Plain, "git_init" | "subdir") => Ok(()),
            _ => Err(LinkError::InvalidAction),
        }
    }
}
