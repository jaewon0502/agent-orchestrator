//! Login homes are shared sequentially. A run must not teach a later
//! judge anything through a conversation, rules, permissions or a shim.
//! Never enumerate the login profile or open credential files.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::{Launch, LaunchError};
use orch_harness::Problem;
use serde::de::{Deserialize, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use sha2::{Digest, Sha256};

const SETTINGS: &str = ".gemini/antigravity-cli/settings.json";
const MCP: &str = ".gemini/config/mcp_config.json";
const SHARED: &str = ".gemini/config/config.json";
const HOOKS: &str = ".gemini/config/hooks.json";
const CLI_HOOKS: &str = ".gemini/antigravity-cli/hooks.json";
const SHIM: &str = ".gemini/antigravity-cli/bin/agentapi";
const FILES: &[&str] = &[
    SETTINGS,
    MCP,
    SHARED,
    HOOKS,
    CLI_HOOKS,
    SHIM,
    ".gemini/GEMINI.md",
    ".gemini/AGENTS.md",
    ".gemini/config/GEMINI.md",
    ".gemini/config/AGENTS.md",
    ".gemini/config/rules",
    ".gemini/config/rules.json",
    ".gemini/config/skills",
    ".gemini/config/skills.json",
    ".gemini/config/plugins",
    ".gemini/config/plugins.json",
    ".gemini/config/agents",
    ".gemini/config/agents.json",
    ".gemini/config/workflows",
    ".gemini/config/workflows.json",
    ".gemini/config/global_workflows",
    ".gemini/config/sidecars",
    ".gemini/antigravity-cli/skills",
    ".agents",
];
const SCRUB: &[&str] = &[
    ".gemini/antigravity-cli/conversations",
    ".gemini/antigravity-cli/conversation_summaries.db",
    ".gemini/antigravity-cli/conversation_summaries.db-wal",
    ".gemini/antigravity-cli/conversation_summaries.db-shm",
    ".gemini/antigravity-cli/jetbox_summaries_proto.pb",
    ".gemini/antigravity-cli/jetbox_summaries.pb",
    ".gemini/antigravity-cli/agyhub_summaries_proto.pb",
    ".gemini/antigravity-cli/agyhub_summaries.pb",
    ".gemini/antigravity-cli/cache/last_conversations.json",
    ".gemini/antigravity-cli/cache/conversation_metadata.json",
    ".gemini/antigravity-cli/brain",
    ".gemini/antigravity-cli/implicit",
    ".gemini/antigravity-cli/knowledge",
    ".gemini/antigravity-cli/memory",
    ".gemini/antigravity-cli/scratch",
    ".gemini/antigravity-cli/worktrees",
    ".gemini/antigravity-cli/plugin_data",
    ".gemini/antigravity-cli/html_artifacts",
    ".gemini/antigravity-cli/browser_recordings",
    "memory",
    SHIM,
];

pub(super) fn layout(home: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let paths = |set: &[&str]| set.iter().map(|s| home.join(s)).collect();
    (paths(FILES), paths(SCRUB))
}

// agy's Go decoder accepts case variants and can merge repeated objects.
// Reject ambiguous keys at all depths before reading the JSON as a map.
const KEYS: &[&str] = &[
    "mcpServers",
    "permissions",
    "allow",
    "deny",
    "toolPermission",
    "useG1Credits",
    "modelProvider",
    "agentMode",
    "enableTerminalSandbox",
    "hooks",
];

struct Strict;
impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        de.deserialize_any(Strict)
    }
}
impl<'de> Visitor<'de> for Strict {
    type Value = Strict;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unambiguous settings")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self, A::Error> {
        let mut seen = BTreeSet::new();
        while let Some(key) = map.next_key::<String>()? {
            let folded = key.to_lowercase().replace('ſ', "s");
            if KEYS
                .iter()
                .any(|k| k.eq_ignore_ascii_case(&folded) && *k != key)
                || !seen.insert(folded)
            {
                return Err(A::Error::custom("ambiguous settings"));
            }
            map.next_value::<Strict>()?;
        }
        Ok(self)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self, A::Error> {
        while seq.next_element::<Strict>()?.is_some() {}
        Ok(self)
    }
    fn visit_unit<E: Error>(self) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_str<E: Error>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_i64<E: Error>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_u64<E: Error>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_f64<E: Error>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_bool<E: Error>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }
}

pub(super) fn object(text: &str) -> Option<Value> {
    let text = text.trim_start_matches('\u{feff}');
    serde_json::from_str::<Strict>(text).ok()?;
    serde_json::from_str::<Value>(text)
        .ok()
        .filter(Value::is_object)
}

fn blank(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => false,
    }
}

fn no_hooks(value: &Value) -> bool {
    value.as_object().is_some_and(|o| o.values().all(blank))
}

fn no_servers(value: &Value) -> bool {
    value.as_object().is_some_and(serde_json::Map::is_empty)
}

// The keys that decide the route, the sandbox, the permission and agent
// modes, hooks and MCP servers of a turn. Which source wins when agy merges
// the login home with --settings is not documented, so a home file may leave
// a key out or repeat exactly what orch wrote for this turn, nothing else.
const SESSION: &[&str] = &[
    "useG1Credits",
    "modelProvider",
    "enableTerminalSandbox",
    "toolPermission",
    "agentMode",
    "hooks",
    "mcpServers",
];

fn permission(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(|s| s.to_ascii_lowercase().replace('_', "-"))
}

fn repeats_session(launch: &Launch, home: &Value) -> bool {
    let Some(orch) = launch
        .argv
        .iter()
        .position(|a| a == "--settings")
        .and_then(|i| launch.argv.get(i + 1))
        .and_then(|file| launch.files.get(Path::new(file)))
        .and_then(|text| object(text))
    else {
        return false;
    };
    SESSION
        .iter()
        .all(|&key| match (home.get(key), orch.get(key)) {
            (None, _) => true,
            // orch never writes hooks or servers; an empty entry adds none.
            (Some(v), None) if key == "hooks" => no_hooks(v),
            (Some(v), None) if key == "mcpServers" => no_servers(v),
            (Some(_), None) => false,
            (Some(v), Some(want)) if key == "toolPermission" => {
                permission(v).is_some_and(|got| Some(got) == permission(want))
            }
            (Some(v), Some(want)) => v == want,
        })
}

fn fingerprint(exe: &Path) -> io::Result<[u8; 32]> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(exe)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.mode() & 0o111 == 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut hash = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let len = file.read(&mut buf)?;
        if len == 0 {
            break;
        }
        hash.update(&buf[..len]);
    }
    Ok(hash.finalize().into())
}

fn names(exe: &Path, named: &str) -> bool {
    exe.to_str() == Some(named) || exe.canonicalize().is_ok_and(|p| p.to_str() == Some(named))
}

fn valid_shim(launch: &Launch, text: &str) -> bool {
    let Some(exe) = launch.argv.first() else {
        return false;
    };
    let Some(named) = text
        .strip_prefix("#!/bin/sh\nexec \"")
        .and_then(|s| s.strip_suffix("\" agentapi \"$@\"\n"))
    else {
        return false;
    };
    if !named.starts_with('/')
        || named
            .chars()
            .any(|c| c.is_control() || matches!(c, '"' | '\\' | '$' | '\x60'))
    {
        return false;
    }
    let exe = Path::new(exe);
    if !exe.is_absolute() {
        return false;
    }
    if names(exe, named) {
        return true;
    }
    // Some installs name an agy on the launch PATH instead of the pinned
    // copy. Compare only PATH entries and the pin, never an arbitrary path
    // taken from the wrapper, and never run the wrapper itself.
    let Some(path) = launch.env.get("PATH") else {
        return false;
    };
    let installed: Vec<PathBuf> = std::env::split_paths(path)
        .map(|dir| dir.join("agy"))
        .filter(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
        })
        .collect();
    // An entry that resolves to the pinned binary wins, so an upgraded agy
    // earlier on PATH does not make the pinned copy's own wrapper foreign.
    let pinned = exe.canonicalize().ok();
    if installed.iter().any(|p| {
        p.is_absolute()
            && p.to_str() == Some(named)
            && pinned.is_some()
            && p.canonicalize().ok() == pinned
    }) {
        return true;
    }
    let Some(found) = installed.first() else {
        return false;
    };
    found.is_absolute()
        && names(found, named)
        && fingerprint(exe).is_ok_and(|pin| fingerprint(found).is_ok_and(|f| f == pin))
}

fn safe(launch: &Launch, rel: &str, text: &str) -> bool {
    if rel == SHIM {
        return valid_shim(launch, text);
    }
    if text.trim_start_matches('\u{feff}').trim().is_empty() && rel != SETTINGS {
        return true;
    }
    let Some(obj) = object(text) else {
        return false;
    };
    match rel {
        SETTINGS | SHARED => blank(&obj["permissions"]["allow"]) && repeats_session(launch, &obj),
        MCP => obj.get("mcpServers").is_none_or(no_servers),
        HOOKS | CLI_HOOKS => no_hooks(&obj),
        _ => false,
    }
}

pub(super) fn check(launch: &Launch, path: &Path, text: Option<&str>) -> Vec<Problem> {
    let Some(text) = text else { return vec![] };
    let rel = launch
        .home_lock
        .as_deref()
        .and_then(|p| path.strip_prefix(p).ok())
        .and_then(Path::to_str);
    if rel.is_some_and(|s| FILES.contains(&s) && safe(launch, s, text)) {
        vec![]
    } else {
        vec![Problem::new("home_file_unsafe", "unsafe agy settings")]
    }
}

fn invalid() -> LaunchError {
    LaunchError("unsafe agy profile".into())
}

fn root(launch: &Launch) -> Result<&Path, LaunchError> {
    let root = launch.home_lock.as_deref().ok_or_else(invalid)?;
    let meta = root.symlink_metadata().map_err(|_| invalid())?;
    let (files, scrub) = layout(root);
    if !root.is_absolute()
        || root.parent().is_none()
        || !meta.is_dir()
        || meta.mode() & 0o077 != 0
        || !launch.env.get("HOME").is_some_and(|s| Path::new(s) == root)
        || launch.home_files != files
        || launch.home_scrub != scrub
    {
        return Err(invalid());
    }
    Ok(root)
}

// Called only with the seat locked, before spawn or after the entire
// process group is gone. Reject links in parents as well as in settings.
fn existing(home: &Path, rel: &str) -> io::Result<Option<fs::Metadata>> {
    let mut path = home.to_owned();
    let mut components = Path::new(rel).components().peekable();
    while let Some(component) = components.next() {
        path.push(component);
        match path.symlink_metadata() {
            Ok(meta) if components.peek().is_none() => return Ok(Some(meta)),
            Ok(meta) if meta.is_dir() => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
    }
    Err(io::ErrorKind::InvalidInput.into())
}

// A store left read-only (a 0o555 module cache, or a worker's chmod) would
// keep carryover for the next turn. The seat is private to orch, so owner
// access is restored on a directory, never through a link.
fn reopen(dir: &Path, meta: &fs::Metadata) -> bool {
    meta.mode() & 0o700 == 0o700
        || fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).is_ok()
}

// Keep removing past an entry that cannot go, so one stuck file never
// leaves the rest of a store behind.
fn remove(path: &Path) -> bool {
    let Ok(meta) = path.symlink_metadata() else {
        return false;
    };
    if !meta.is_dir() {
        // A symlink at the leaf is itself carryover. Never follow it.
        return fs::remove_file(path).is_ok();
    }
    let mut clean = reopen(path, &meta);
    match fs::read_dir(path) {
        Ok(listing) => {
            // Close the listing first: a deep tree must not hold one open
            // directory per level.
            let entries: Vec<_> = listing.map(|e| e.map(|e| e.path())).collect();
            for entry in entries {
                clean &= entry.is_ok_and(|p| remove(&p));
            }
        }
        Err(_) => clean = false,
    }
    // Full paths stop at PATH_MAX. The descriptor-relative remove_dir_all
    // reaches deeper, also never follows a link, and still fails on an
    // entry that cannot go.
    (clean && fs::remove_dir(path).is_ok()) || fs::remove_dir_all(path).is_ok()
}

// Parents must be real directories, as in `existing`.
fn clear(home: &Path, rel: &str) -> bool {
    let mut path = home.to_owned();
    let mut components = Path::new(rel).components().peekable();
    while let Some(component) = components.next() {
        path.push(component);
        match path.symlink_metadata() {
            Ok(_) if components.peek().is_none() => return remove(&path),
            Ok(meta) if meta.is_dir() && reopen(&path, &meta) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return true,
            _ => return false,
        }
    }
    false
}

// Clear every store even after one fails, then report the failure.
fn scrub(home: &Path) -> Result<(), LaunchError> {
    let mut clean = true;
    for &rel in SCRUB {
        clean &= clear(home, rel);
    }
    if clean { Ok(()) } else { Err(invalid()) }
}

fn validate(launch: &Launch, home: &Path) -> Result<(), LaunchError> {
    const MAX: u64 = 1 << 20;
    for &rel in FILES {
        let Some(meta) = existing(home, rel).map_err(|_| invalid())? else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX || meta.nlink() != 1 {
            return Err(invalid());
        }
        let mut text = String::new();
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(home.join(rel))
            .map_err(|_| invalid())?;
        let actual = file.metadata().map_err(|_| invalid())?;
        if meta.ino() != actual.ino() || meta.dev() != actual.dev() {
            return Err(invalid());
        }
        file.take(MAX + 1)
            .read_to_string(&mut text)
            .map_err(|_| invalid())?;
        if text.len() as u64 > MAX || !safe(launch, rel, &text) {
            return Err(invalid());
        }
    }
    Ok(())
}

/// Clear only the documented conversation stores, then inspect settings.
/// The caller must first acquire a lease on this manager-owned, private seat.
///
/// # Errors
/// Returns a path-free refusal for unsafe files or failed cleanup.
pub fn prepare_home(launch: &Launch) -> Result<(), LaunchError> {
    let home = root(launch)?;
    scrub(home)?;
    validate(launch, home)
}

/// Inspect the shim and settings before clearing any carryover. Call after
/// the child group has stopped, still holding the same exclusive lease.
///
/// # Errors
/// Returns a path-free refusal for unsafe files or failed cleanup.
pub fn finish_home(launch: &Launch) -> Result<(), LaunchError> {
    let home = root(launch)?;
    let result = validate(launch, home);
    result.and(scrub(home))
}
