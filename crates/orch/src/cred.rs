//! `orch cred add <kind>` (DESIGN.md §19.3, §23.1): at the person's own terminal, the login
//! of a CLI, or the hidden input of a key, a token or the webhook address. The screen runs it
//! too, while it steps aside (§26.13). Nothing here reads a login or prints a value.

use std::path::Path;
use std::sync::Arc;

use orch_client::{EngineClient as _, SocketClient, human_socket};
use orch_contract::{ActionKind, ActionParams, ActionRequest, ActionResult, Expect, LoginState};
use orch_engine::manager::ports::Clock as _;
use orch_engine::manager::runtime;
use orch_engine::manager::turn::google_seats;
use orch_engine::platform::secrets::{self, NotKept, Secrets};
use orch_engine::platform::{System, setup_file};

use crate::entry::{Place, at_terminal, refuse, request_id, tell, under_agent};
use crate::light::{Msg, Reply, line, locale};

pub(crate) fn add(place: &Place, kind: &str) -> Reply {
    if !at_terminal() {
        return refuse(Msg::SayNoTerminal, &[]);
    }
    if under_agent() {
        return refuse(Msg::CredAgentCli, &[]);
    }
    if !place.paths.db().exists() {
        return refuse(Msg::SayNotReady, &[]);
    }
    let named = [("kind", kind)];
    if secrets::KINDS.contains(&kind) {
        for note in notes(kind) {
            tell(note, &[]);
        }
        tell(Msg::CredValue, &named);
        let commands = Arc::new(System);
        let mut store = Secrets::with_backend(secrets::backend(), &place.paths, commands);
        let now = runtime::WallClock.now();
        return match store.ask(kind) {
            Ok(()) if setup_file::record_credential(&place.paths, kind, now).is_ok() => {
                Reply::out(0, line(locale(), Msg::CredStored, &named))
            }
            Err(NotKept::TooLong) => {
                // Without the note only the date of a value that is gone stays behind.
                let _ = setup_file::forget_credential(&place.paths, kind);
                refuse(Msg::CredTooLong, &named)
            }
            _ => refuse(Msg::CredNotStored, &named),
        };
    }
    let homes: Vec<u8> = match kind {
        "claude" => vec![1],
        // As many as run at a time.
        "agy" => (1..=google_seats(&place.paths).unwrap_or(1)).collect(),
        "codex" => {
            let there = |n: &u8| place.paths.root.join(format!("codex-homes/{n}")).is_dir();
            let made: Vec<u8> = (1..=8).filter(there).collect();
            if made.is_empty() { vec![1] } else { made }
        }
        _ => return refuse(Msg::CredUnknown, &[("kinds", &kinds())]),
    };
    // A person closes one that is logged in already with Ctrl+C.
    for n in homes {
        if let Err(reply) = place.login(kind, n) {
            return reply;
        }
    }
    // The CLI's own exit says little: agy is left with Ctrl+C. The free check decides.
    let msg = match recheck(&place.paths.root, kind) {
        Some(LoginState::Ok) => Msg::CredLoggedIn,
        Some(LoginState::Missing) => return refuse(Msg::CredNoLogin, &[("harness", kind)]),
        _ => Msg::CredUnchecked,
    };
    Reply::out(0, line(locale(), msg, &[("harness", kind)]))
}

/// What a person should know before giving the value: no route uses an API key yet (§4.5), and
/// Google may learn from what a key of its free tier sends (`U18`).
fn notes(kind: &str) -> Vec<Msg> {
    let mut notes = Vec::new();
    if kind.ends_with("-api") {
        notes.push(Msg::CredKeptOnly);
    }
    if kind == "gemini-api" {
        notes.push(Msg::CredFreeTier);
    }
    notes
}

/// What can follow `orch cred add`.
fn kinds() -> String {
    let mut all = vec!["claude", "agy", "codex"];
    all.extend(secrets::KINDS);
    all.join(", ")
}

/// Has the running manager look at the login again, which lets its routes run. `None` without
/// a manager.
fn recheck(root: &Path, harness: &str) -> Option<LoginState> {
    let mut client = SocketClient::new(human_socket(root));
    client.hello().ok()?;
    let answer = client.act(&ActionRequest {
        request_id: request_id()?,
        action: ActionKind::CliRecheck,
        item_id: None,
        target: None,
        params: ActionParams::CliRecheck {
            harness: harness.to_owned(),
        },
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    });
    match answer.ok()?.result? {
        ActionResult::CliDetect { detect } => Some(detect.login),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_person_reads_what_an_api_key_does_before_giving_it() {
        assert!(notes("webhook").is_empty() && notes("setup-token").is_empty());
        assert_eq!(notes("anthropic-api").len(), 1);
        assert_eq!(notes("gemini-api").len(), 2);
    }
}
