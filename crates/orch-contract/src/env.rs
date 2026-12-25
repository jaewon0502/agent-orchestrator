//! DESIGN.md §27.9. Generated from the design's sketches by a scratch script and then
//! checked in: the field names, meanings and enum values in DESIGN.md are canonical, this file
//! is their container (docs/RUST_ARCHITECTURE.md §6). Field notes live in DESIGN.md.

#![allow(clippy::struct_excessive_bools, clippy::large_enum_variant)]

#[allow(unused_imports)]
use crate::*;
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use std::collections::BTreeMap;

/// DESIGN.md §27.9 `Ecosystem`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Ecosystem {
    #[serde(rename = "pypi")]
    Pypi,
    #[serde(rename = "npm")]
    Npm,
    #[serde(rename = "crates")]
    Crates,
    #[serde(rename = "go")]
    Go,
    #[serde(rename = "system")]
    System,
}

impl Ecosystem {
    pub const ALL: [Ecosystem; 5] = [
        Ecosystem::Pypi,
        Ecosystem::Npm,
        Ecosystem::Crates,
        Ecosystem::Go,
        Ecosystem::System,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Ecosystem::Pypi => "pypi",
            Ecosystem::Npm => "npm",
            Ecosystem::Crates => "crates",
            Ecosystem::Go => "go",
            Ecosystem::System => "system",
        }
    }
}

/// DESIGN.md §27.9 `Toolchain`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Toolchain {
    pub lang: String,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub version: Option<String>,
    pub manager: String,
}

/// DESIGN.md §27.9 `PackageSpec`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageSpec {
    pub ecosystem: Ecosystem,
    pub name: String,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub version_spec: Option<String>,
    pub source: String,
    pub approved_by: String,
    #[serde(default)]
    pub request_id: Option<String>,
}

/// DESIGN.md §27.9 `PackageChange`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum PackageChange {
    #[serde(rename = "add")]
    Add,
    #[serde(rename = "upgrade")]
    Upgrade,
    #[serde(rename = "remove")]
    Remove,
}

impl PackageChange {
    pub const ALL: [PackageChange; 3] = [
        PackageChange::Add,
        PackageChange::Upgrade,
        PackageChange::Remove,
    ];

    /// The JSON value.
    pub const fn as_str(self) -> &'static str {
        match self {
            PackageChange::Add => "add",
            PackageChange::Upgrade => "upgrade",
            PackageChange::Remove => "remove",
        }
    }
}

/// DESIGN.md §27.9 `PackageRequest`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageRequest {
    pub request_id: String,
    pub goal_id: String,
    pub card_id: String,
    pub attempt_id: String,
    pub ecosystem: Ecosystem,
    pub name: String,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub version_spec: Option<String>,
    pub change: PackageChange,
    pub reason: DisplayText,
    pub state: String,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub decided_by: Option<String>,
    /// How a package of the machine gets there, while its request waits. Added after the contract
    /// was fixed, so `None` writes no key (§27.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<SystemPackage>,
}

/// DESIGN.md §27.9 `SystemPackage`: what a yes to a request of the ecosystem `system` does.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemPackage {
    /// The line orch runs after a yes, or with `by_hand` the one the person runs. `None`: orch
    /// does not know the package tool of this machine.
    #[serde(deserialize_with = "crate::json::nullable")]
    pub command: Option<String>,
    /// Why the person has to run it. A yes then says that they did.
    #[serde(deserialize_with = "crate::json::nullable")]
    pub by_hand: Option<MessageRef>,
    /// Why the package is not there after the last yes.
    #[serde(deserialize_with = "crate::json::nullable")]
    pub failed: Option<MessageRef>,
    /// The end of what the package tool said then, with secrets masked.
    #[serde(deserialize_with = "crate::json::nullable")]
    pub said: Option<DisplayText>,
}

/// DESIGN.md §27.9 `LocalEnv`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalEnv {
    pub kind: String,
    pub path: String,
    pub cache_key: String,
}

/// DESIGN.md §27.9 `DockerEnv`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DockerEnv {
    pub base_image: String,
    pub dockerfile_sha256: String,
    pub image_tag: String,
    pub build: String,
}

/// DESIGN.md §27.9 `EnvPolicy`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvPolicy {
    pub allow: Vec<String>,
    pub deny_patterns: Vec<String>,
    pub passthrough: Vec<String>,
}

/// DESIGN.md §27.9 `NetworkPolicy`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkPolicy {
    pub install_registries: Vec<String>,
    pub checks: NetworkNeed,
}

/// DESIGN.md §27.9 `GpuPolicy`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GpuPolicy {
    pub mps: bool,
    pub cuda: bool,
}

/// DESIGN.md §27.9 `MockBoundary`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MockBoundary {
    pub name: String,
    pub base_url_env: String,
    pub fixture_dir: String,
}

/// DESIGN.md §27.9 `EnvConfig`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvConfig {
    pub env_id: String,
    pub toolchains: Vec<Toolchain>,
    pub packages: Vec<PackageSpec>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub local_env: Option<LocalEnv>,
    #[serde(deserialize_with = "crate::json::nullable")]
    pub metric_docker: Option<DockerEnv>,
    pub env_policy: EnvPolicy,
    pub network: NetworkPolicy,
    pub gpu: GpuPolicy,
    pub external_api_mocks: Vec<MockBoundary>,
    pub lockfiles: Vec<String>,
    pub hash: String,
}
