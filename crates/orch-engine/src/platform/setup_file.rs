//! `setup.json` in the state directory (0600): how far the promotion to unattended mode went
//! and the name the background jobs are registered under (DESIGN.md §23.2, §19.4). The name is
//! the person's, so it stays in this local file.

use std::io::{self, Read as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;
use std::time::Duration;

use orch_contract::{PromoteStep, StepStatus};
use serde_json::{Map, Value, json};

use super::{Commands, write_file};
use crate::state::StatePaths;

const MAX_BYTES: u64 = 1 << 16;
/// How long a tool may take to name the person or the machine.
const LOOK: Duration = Duration::from_secs(5);
/// A label prefix as launchd takes it.
const PREFIX_MAX: usize = 64;
const COMPUTER_MAX: usize = 40;

fn path(paths: &StatePaths) -> PathBuf {
    paths.root.join("setup.json")
}

/// The file's fields. Empty when there is none, or when it is not one this version writes.
fn read(paths: &StatePaths) -> Map<String, Value> {
    let read = || -> io::Result<Vec<u8>> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path(paths))?;
        let mut bytes = Vec::new();
        file.take(MAX_BYTES).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    read()
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(|v| v["v"] == 1)
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_else(|| Map::from_iter([("v".to_owned(), json!(1))]))
}

/// Change the fields with `edit`, which says whether it did. No other process changes them in
/// between: `orch cred add` writes here while a manager runs.
fn change(
    paths: &StatePaths,
    edit: impl FnOnce(&mut Map<String, Value>) -> bool,
) -> io::Result<()> {
    // The folder is locked and not the file, which each change replaces. Dropped, it is free.
    let folder = std::fs::File::open(&paths.root)?;
    folder.lock()?;
    let mut fields = read(paths);
    if edit(&mut fields) {
        write_file(&path(paths), &format!("{}\n", Value::Object(fields)), 0o600)?;
    }
    Ok(())
}

/// What the promotion recorded of each step, in the wizard's order: `ok`, `failed` or
/// `skipped`, else `pending`.
#[must_use]
pub fn steps(paths: &StatePaths) -> Vec<(PromoteStep, StepStatus)> {
    let fields = read(paths);
    let recorded = fields.get("promote");
    PromoteStep::ALL
        .into_iter()
        .map(|step| {
            let status = recorded
                .and_then(|steps| steps.get(step.as_str()))
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            (step, status.unwrap_or(StepStatus::Pending))
        })
        .collect()
}

/// What the promotion recorded of `step`.
#[must_use]
pub fn step(paths: &StatePaths, step: PromoteStep) -> StepStatus {
    steps(paths)
        .into_iter()
        .find(|(s, _)| *s == step)
        .map_or(StepStatus::Pending, |(_, status)| status)
}

/// Record what `step` came to.
///
/// # Errors
/// The file cannot be written.
pub fn record_step(paths: &StatePaths, step: PromoteStep, status: StepStatus) -> io::Result<()> {
    put(paths, "promote", step.as_str(), json!(status.as_str()))
}

/// Forget how far the promotion went.
///
/// # Errors
/// The file cannot be written.
pub fn forget_steps(paths: &StatePaths) -> io::Result<()> {
    change(paths, |fields| fields.remove("promote").is_some())
}

/// When the person last stored a value of each kind (`orch cred add`). The values themselves
/// are in the secret store.
#[must_use]
pub fn credentials(paths: &StatePaths) -> Vec<(String, f64)> {
    read(paths)
        .get("credentials")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(kind, at)| Some((kind.clone(), at.as_f64()?)))
        .collect()
}

/// Note that the person stored a value of `kind` at `at`.
///
/// # Errors
/// The file cannot be written.
pub fn record_credential(paths: &StatePaths, kind: &str, at: f64) -> io::Result<()> {
    put(paths, "credentials", kind, json!(at))
}

/// Forget that a value of `kind` is stored.
///
/// # Errors
/// The file cannot be written.
pub fn forget_credential(paths: &StatePaths, kind: &str) -> io::Result<()> {
    change(paths, |fields| {
        let stored = fields.get_mut("credentials").and_then(Value::as_object_mut);
        stored.is_some_and(|all| all.remove(kind).is_some())
    })
}

/// The service behind the webhook, as the last test of it found.
#[must_use]
pub fn channel(paths: &StatePaths) -> Option<String> {
    let fields = read(paths);
    Some(fields.get("webhook")?.get("channel")?.as_str()?.to_owned())
}

/// Note the service behind the webhook.
///
/// # Errors
/// The file cannot be written.
pub fn record_channel(paths: &StatePaths, channel: &str) -> io::Result<()> {
    put(paths, "webhook", "channel", json!(channel))
}

/// Set `name` of the object `part`.
fn put(paths: &StatePaths, part: &str, name: &str, value: Value) -> io::Result<()> {
    change(paths, |fields| {
        let inner = fields.entry(part).or_insert_with(|| json!({}));
        if !inner.is_object() {
            *inner = json!({});
        }
        inner[name] = value;
        true
    })
}

fn valid_prefix(prefix: &str) -> bool {
    prefix.len() <= PREFIX_MAX
        && prefix.starts_with(|c: char| c.is_ascii_alphanumeric())
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
}

/// The prefix of the jobs' labels as it was stored.
#[must_use]
pub fn stored_prefix(paths: &StatePaths) -> Option<String> {
    let fields = read(paths);
    let prefix = fields.get("names")?.get("label_prefix")?.as_str()?;
    valid_prefix(prefix).then(|| prefix.to_owned())
}

/// The prefix of the jobs' labels: the stored one, else `io.github.<login>` or, without a
/// login, `local.<computer name>`, which is then stored (§19.4).
///
/// # Errors
/// The file cannot be written.
pub fn label_prefix(paths: &StatePaths, commands: &dyn Commands) -> io::Result<String> {
    if let Some(prefix) = stored_prefix(paths) {
        return Ok(prefix);
    }
    let (kind, name, prefix) = match login(commands) {
        Some(login) => {
            let prefix = format!("io.github.{}", login.to_ascii_lowercase());
            ("github", login, prefix)
        }
        None => {
            let name = computer(commands);
            let prefix = format!("local.{name}");
            ("computer", name, prefix)
        }
    };
    let names = json!({"kind": kind, "name": name, "label_prefix": prefix});
    change(paths, |fields| {
        fields.insert("names".to_owned(), names);
        true
    })?;
    Ok(prefix)
}

fn line(commands: &dyn Commands, argv: &[&str]) -> Option<String> {
    let ran = commands.run(argv, "", LOOK);
    ran.ok.then(|| ran.text.trim().to_owned())
}

/// The person's GitHub login, from `gh` or else from the git configuration.
fn login(commands: &dyn Commands) -> Option<String> {
    let gh = [
        "/usr/bin/env",
        "GH_PROMPT_DISABLED=1",
        "GH_NO_UPDATE_NOTIFIER=1",
        "gh",
        "api",
        "--hostname",
        "github.com",
        "user",
        "--jq",
        ".login",
    ];
    let git = [
        "/usr/bin/env",
        "git",
        "config",
        "--global",
        "--get",
        "github.user",
    ];
    [gh.as_slice(), git.as_slice()]
        .into_iter()
        .filter_map(|argv| line(commands, argv))
        .find(|name| {
            (1..=39).contains(&name.len())
                && !name.starts_with('-')
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// The computer's name in lower case letters, digits and single hyphens.
fn computer(commands: &dyn Commands) -> String {
    let clean = |raw: &str| {
        let words: Vec<String> = raw
            .to_ascii_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_owned)
            .collect();
        let mut name = words.join("-");
        name.truncate(COMPUTER_MAX);
        name.trim_end_matches('-').to_owned()
    };
    let local = cfg!(target_os = "macos")
        .then(|| line(commands, &["/usr/sbin/scutil", "--get", "LocalHostName"]))
        .flatten();
    let host = || {
        let full = line(commands, &["/usr/bin/env", "uname", "-n"])?;
        Some(full.split('.').next().unwrap_or_default().to_owned())
    };
    [local, host()]
        .into_iter()
        .flatten()
        .map(|raw| clean(&raw))
        .find(|name| !name.is_empty())
        .unwrap_or_else(|| "orch-host".to_owned())
}

#[cfg(test)]
mod tests {
    use super::super::Ran;
    use super::super::tests::{Recorded, ok};
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn steps_and_the_name_share_one_private_file() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StatePaths::new(dir.path());
        assert_eq!(step(&paths, PromoteStep::Daemon), StepStatus::Pending);
        let tools = Recorded::new(|argv| {
            if argv.contains(&"gh") {
                ok("Some-One\n")
            } else {
                Ran::default()
            }
        });
        assert_eq!(label_prefix(&paths, &tools).unwrap(), "io.github.some-one");
        record_step(&paths, PromoteStep::Daemon, StepStatus::Ok).unwrap();
        record_step(&paths, PromoteStep::Webhook, StepStatus::Failed).unwrap();
        assert_eq!(step(&paths, PromoteStep::Daemon), StepStatus::Ok);
        assert_eq!(step(&paths, PromoteStep::Webhook), StepStatus::Failed);
        let mode = path(&paths).metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // The stored name is taken without asking again.
        tools.taken();
        assert_eq!(label_prefix(&paths, &tools).unwrap(), "io.github.some-one");
        assert!(tools.taken().is_empty());
        forget_steps(&paths).unwrap();
        assert_eq!(step(&paths, PromoteStep::Daemon), StepStatus::Pending);
        assert!(stored_prefix(&paths).is_some());
    }

    #[test]
    fn without_a_login_the_computer_names_the_jobs() {
        for (host, prefix) in [
            ("My Mac_Pro.local\n", "local.my-mac-pro"),
            ("...\n", "local.orch-host"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let tools = Recorded::new(move |argv| match argv {
                [.., "gh", "api", _, _, _, _, _] => ok("-not a login\n"),
                [.., "uname", "-n"] => ok(host),
                _ => Ran::default(),
            });
            let paths = StatePaths::new(dir.path());
            assert_eq!(label_prefix(&paths, &tools).unwrap(), prefix);
        }
    }

    /// `orch cred add` notes a value while the manager records a step.
    #[test]
    fn changes_made_at_the_same_time_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StatePaths::new(dir.path());
        std::thread::scope(|s| {
            for writer in 0..4 {
                let paths = &paths;
                s.spawn(move || {
                    for n in 0..10 {
                        record_credential(paths, &format!("k{writer}-{n}"), 1.0).unwrap();
                    }
                });
            }
        });
        assert_eq!(credentials(&paths).len(), 40);
        forget_credential(&paths, "k0-0").unwrap();
        assert_eq!(credentials(&paths).len(), 39);
    }

    #[test]
    fn a_link_in_the_files_place_is_replaced_and_never_followed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StatePaths::new(dir.path());
        let other = dir.path().join("other.json");
        std::fs::write(&other, r#"{"v":1,"promote":{"daemon":"ok"}}"#).unwrap();
        std::os::unix::fs::symlink(&other, path(&paths)).unwrap();
        assert_eq!(step(&paths, PromoteStep::Daemon), StepStatus::Pending);
        record_step(&paths, PromoteStep::Remote, StepStatus::Skipped).unwrap();
        assert!(path(&paths).symlink_metadata().unwrap().is_file());
        assert!(std::fs::read_to_string(&other).unwrap().contains("daemon"));
    }
}
