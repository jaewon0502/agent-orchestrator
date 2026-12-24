//! Where the person's keys, tokens and the webhook address are kept (DESIGN.md §19, §27.11):
//! the macOS keychain under the service `agent-orchestrator`, or a 0600 file on Linux. A value
//! is typed at the person's own terminal without being shown. It never enters an argument, the
//! database or a log, and nothing here prints one.

use std::io::{self, BufRead as _, Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use orch_contract::{SecretStore, SecretsBackend};

use super::{Commands, write_file};
use crate::state::StatePaths;

const SERVICE: &str = "agent-orchestrator";
const SECURITY: &str = "/usr/bin/security";
const TOOL: Duration = Duration::from_secs(10);
const MAX_VALUE: usize = 16 << 10;
/// What the prompt of macOS (getpass) takes. It drops the rest of a longer value silently.
const PROMPT_MAX: usize = 128;

/// The name the webhook address is kept under unless `[alerts]` names another.
pub const WEBHOOK: &str = "webhook";

/// The kinds of value `orch cred add` asks for (§19.3), each kept under its own name.
pub const KINDS: [&str; 6] = [
    crate::manager::SETUP_TOKEN,
    "anthropic-api",
    "gemini-api",
    "openai-api",
    "hf-token",
    WEBHOOK,
];

/// Whether `account` can name a kept value: it is part of a file name and of an argument.
#[must_use]
pub fn valid_account(account: &str) -> bool {
    (1..=64).contains(&account.len())
        && account.starts_with(|c: char| c.is_ascii_alphanumeric())
        && account
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// The person's kept values.
pub struct Secrets {
    backend: SecretsBackend,
    commands: Arc<dyn Commands>,
    folder: PathBuf,
}

/// Why a value the person typed is not kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotKept {
    /// The person gave none, or the store did not take it.
    Failed,
    /// It has [`PROMPT_MAX`] characters or more, and macOS cut it off there. The value that was
    /// kept before is gone too: the system's tool had replaced it.
    TooLong,
}

/// Where this system keeps the person's keys.
#[must_use]
pub fn backend() -> SecretsBackend {
    if cfg!(target_os = "macos") {
        SecretsBackend::Keychain
    } else {
        SecretsBackend::File0600
    }
}

impl Secrets {
    #[must_use]
    pub fn with_backend(
        backend: SecretsBackend,
        paths: &StatePaths,
        commands: Arc<dyn Commands>,
    ) -> Self {
        Self {
            backend,
            commands,
            folder: paths.root.join("secrets"),
        }
    }

    fn file(&self, account: &str) -> PathBuf {
        self.folder.join(account)
    }

    /// Look at the value just typed for `account`. One that fills the system's prompt was
    /// probably cut off, and is taken away again.
    fn whole(&self, account: &str) -> Result<(), NotKept> {
        let value = self.read(account).map_err(|_| NotKept::Failed)?;
        if value.len() >= PROMPT_MAX {
            let delete = [
                SECURITY,
                "delete-generic-password",
                "-s",
                SERVICE,
                "-a",
                account,
            ];
            let deleted = self.commands.run(&delete, "", TOOL).ok;
            return Err(if deleted {
                NotKept::TooLong
            } else {
                NotKept::Failed
            });
        }
        Ok(())
    }

    /// Ask for the value of `account` at this process's terminal and keep it. On macOS the
    /// system's own tool asks.
    ///
    /// # Errors
    /// Why nothing is kept.
    pub fn ask(&mut self, account: &str) -> Result<(), NotKept> {
        if !valid_account(account) {
            return Err(NotKept::Failed);
        }
        let asked = match self.backend {
            // `-w` last and without a value: the tool prompts and shows nothing.
            SecretsBackend::Keychain => self.commands.ask(&[
                SECURITY,
                "add-generic-password",
                "-s",
                SERVICE,
                "-a",
                account,
                "-U",
                "-w",
            ]),
            _ => typed_unseen()
                .and_then(|value| self.keep(account, &value))
                .is_ok(),
        };
        if !asked {
            Err(NotKept::Failed)
        } else if self.backend == SecretsBackend::Keychain {
            self.whole(account)
        } else {
            Ok(())
        }
    }

    /// Keep `value` in the file of `account`.
    fn keep(&self, account: &str, value: &str) -> io::Result<()> {
        match std::fs::DirBuilder::new().mode(0o700).create(&self.folder) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        write_file(&self.file(account), value, 0o600)
    }
}

impl SecretStore for Secrets {
    fn kind(&self) -> SecretsBackend {
        self.backend
    }

    fn has(&self, account: &str) -> bool {
        if !valid_account(account) {
            return false;
        }
        match self.backend {
            // Without `-w` the tool tells of the item and leaves its value out.
            SecretsBackend::Keychain => {
                let find = [
                    SECURITY,
                    "find-generic-password",
                    "-s",
                    SERVICE,
                    "-a",
                    account,
                ];
                self.commands.run(&find, "", TOOL).ok
            }
            _ => self
                .file(account)
                .symlink_metadata()
                .is_ok_and(|m| m.is_file()),
        }
    }

    fn put_interactive(&mut self, account: &str) -> bool {
        self.ask(account).is_ok()
    }

    fn read(&self, account: &str) -> Result<String, String> {
        if !valid_account(account) {
            return Err("invalid account name".to_owned());
        }
        let missing = || format!("no stored value for {account}");
        let text = match self.backend {
            SecretsBackend::Keychain => {
                let find = [
                    SECURITY,
                    "find-generic-password",
                    "-s",
                    SERVICE,
                    "-a",
                    account,
                    "-w",
                ];
                let ran = self.commands.secret(&find, TOOL);
                if !ran.ok {
                    return Err(missing());
                }
                ran.text
            }
            _ => {
                let mut text = String::new();
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
                    .open(self.file(account))
                    .map_err(|_| missing())?;
                let private = file
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.mode() & 0o077 == 0);
                if !private {
                    return Err(format!("the file of {account} is open to others"));
                }
                file.take(MAX_VALUE as u64)
                    .read_to_string(&mut text)
                    .map_err(|_| missing())?;
                text
            }
        };
        let value = text.trim();
        if value.is_empty() {
            Err(missing())
        } else {
            Ok(value.to_owned())
        }
    }
}

/// One line typed at the terminal while it shows nothing.
fn typed_unseen() -> io::Result<String> {
    let tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_CLOEXEC)
        .open("/dev/tty")?;
    let fd = tty.as_raw_fd();
    let mut before = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: `fd` is open and `before` is written before it is read.
    let before = unsafe {
        if libc::tcgetattr(fd, before.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        before.assume_init()
    };
    let mut quiet = before;
    quiet.c_lflag &= !libc::ECHO;
    // Without the signal keys a Ctrl+C cannot leave the terminal silent behind it.
    quiet.c_lflag &= !libc::ISIG;
    // SAFETY: `fd` is open and `quiet` is a whole termios.
    if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &raw const quiet) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut line = String::new();
    let read = (&tty)
        .write_all(b"> ")
        .and_then(|()| io::BufReader::new((&tty).take(MAX_VALUE as u64)).read_line(&mut line));
    // SAFETY: as above.
    unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &raw const before) };
    let _ = (&tty).write_all(b"\n");
    read?;
    let value = line.trim();
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::super::Ran;
    use super::super::tests::{Recorded, ok};
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn a_kept_file_is_private_and_one_open_to_others_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StatePaths::new(dir.path());
        let tools = Arc::new(Recorded::new(|_| Ran::default()));
        let store = Secrets::with_backend(SecretsBackend::File0600, &paths, tools.clone());
        assert!(!store.has("webhook") && store.read("webhook").is_err());
        store.keep("webhook", "value-one\n").unwrap();
        assert!(store.has("webhook"));
        assert_eq!(store.read("webhook").unwrap(), "value-one");
        let file = dir.path().join("secrets/webhook");
        let mode = |p: &std::path::Path| p.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&file), mode(file.parent().unwrap())), (0o600, 0o700));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        let why = store.read("webhook").unwrap_err();
        assert!(!why.contains("value-one"));
        assert!(!store.has("../setup.json") && store.read("-w").is_err());
        assert!(tools.taken().is_empty());
    }

    /// The tool's prompt takes 128 characters and drops the rest without a word.
    #[test]
    fn a_value_the_prompt_cut_off_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let typed = Arc::new(std::sync::Mutex::new(String::new()));
        let kept = Arc::clone(&typed);
        let tools = Arc::new(Recorded::new(move |argv| match argv {
            [_, "find-generic-password", .., "-w"] => ok(&kept.lock().unwrap()),
            [_, "delete-generic-password", ..] => {
                kept.lock().unwrap().clear();
                ok("")
            }
            _ => ok(""),
        }));
        let paths = StatePaths::new(dir.path());
        let mut store = Secrets::with_backend(SecretsBackend::Keychain, &paths, tools);
        *typed.lock().unwrap() = "k".repeat(127);
        assert!(store.put_interactive("openai-api"));
        *typed.lock().unwrap() = "k".repeat(128);
        assert_eq!(store.ask("openai-api"), Err(NotKept::TooLong));
        assert!(store.read("openai-api").is_err(), "half a key is no key");
    }

    #[test]
    fn a_value_that_cannot_be_read_back_does_not_count_as_kept() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Arc::new(Recorded::new(|argv| {
            if argv.last() == Some(&"-w") && argv[1] == "find-generic-password" {
                Ran::default()
            } else {
                ok("")
            }
        }));
        let paths = StatePaths::new(dir.path());
        let mut store = Secrets::with_backend(SecretsBackend::Keychain, &paths, tools.clone());
        assert_eq!(store.ask("openai-api"), Err(NotKept::Failed));
        // It may be whole, behind a locked keychain.
        assert!(tools.taken().iter().all(|c| !c.contains("delete")));
    }

    /// The value is typed at the keychain tool's own prompt, so no argument carries it.
    #[test]
    fn the_keychain_tool_asks_for_the_value_itself() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Arc::new(Recorded::new(|argv| {
            if argv.last() == Some(&"-w") {
                ok("kept-value\n")
            } else {
                ok("")
            }
        }));
        let mut store = Secrets::with_backend(
            SecretsBackend::Keychain,
            &StatePaths::new(dir.path()),
            tools.clone(),
        );
        assert!(store.put_interactive("anthropic-api") && store.has("anthropic-api"));
        assert_eq!(store.read("anthropic-api").unwrap(), "kept-value");
        let calls = tools.taken();
        assert_eq!(
            calls[0],
            "/usr/bin/security add-generic-password -s agent-orchestrator -a anthropic-api -U -w"
        );
        assert!(calls[1].contains(" find-generic-password ") && calls[1].ends_with(" -w"));
        assert!(
            !calls[2].ends_with(" -w"),
            "looking for it asks for no value"
        );
        assert!(!store.put_interactive("a b"));
        assert!(tools.taken().is_empty());
    }
}
