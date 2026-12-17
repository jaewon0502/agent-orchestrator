//! DESIGN.md §27.11. Generated from the design's sketches by a scratch script and then
//! checked in: the field names, meanings and enum values in DESIGN.md are canonical, this file
//! is their container (docs/RUST_ARCHITECTURE.md §6). Field notes live in DESIGN.md.

#![allow(clippy::struct_excessive_bools, clippy::large_enum_variant)]

#[allow(unused_imports)]
use crate::*;
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use std::collections::BTreeMap;

/// DESIGN.md §27.11 `DaemonSpec`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonSpec {
    pub label: String,
    pub program_args: Vec<String>,
    pub state_dir: String,
    pub keep_alive: bool,
}

/// DESIGN.md §27.11 `DaemonStatus`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonStatus {
    pub installed: bool,
    pub running: bool,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub pid: Option<i64>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub last_exit: Option<i64>,
}

/// DESIGN.md §27.11 `DaemonBackend`.
pub trait DaemonBackend {
    /// launchd, systemd user unit or none.
    fn kind(&self) -> &str;
    fn install(&mut self, spec: &DaemonSpec) -> Result<(), String>;
    fn uninstall(&mut self) -> Result<(), String>;
    fn status(&self) -> Result<DaemonStatus, String>;
}

/// DESIGN.md §27.11 `Notifier`.
pub trait Notifier {
    /// macOS notification, notify-send or a webhook.
    fn kind(&self) -> &str;
    /// No free text: a message key, the item and its level.
    fn send(&mut self, n: &Notification) -> bool;
}

/// DESIGN.md §27.11 `SecretsBackend`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SecretsBackend {
    #[serde(rename = "keychain")]
    Keychain,
    #[serde(rename = "file_0600")]
    File0600,
}

impl SecretsBackend {
    pub const ALL: [SecretsBackend; 2] = [SecretsBackend::Keychain, SecretsBackend::File0600];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            SecretsBackend::Keychain => "keychain",
            SecretsBackend::File0600 => "file_0600",
        }
    }
}

/// DESIGN.md §27.11 `SecretStore`.
pub trait SecretStore {
    fn kind(&self) -> SecretsBackend;
    fn has(&self, account: &str) -> bool;
    /// Asked by the OS tool or an orch helper while the TUI is suspended; the TUI never sees
    /// the value.
    fn put_interactive(&mut self, account: &str) -> bool;
    /// Engine only, to put into a worker's environment.
    fn read(&self, account: &str) -> Result<String, String>;
}

/// DESIGN.md §27.11 `Notification`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Notification {
    pub title: MessageRef,
    pub item_id: String,
    pub level: Level,
}
