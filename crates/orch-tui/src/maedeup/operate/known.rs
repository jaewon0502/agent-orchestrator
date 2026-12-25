//! What the home tells of the engine's settings, which do not come with the feed: how many CLIs
//! are logged in (DESIGN.md §23.1, §26.1), and the one question about desktop notifications
//! (§25.5). Beside it the number of waiting decisions for the title of the terminal's tab.
use super::{Link, Operate, P, Request, Step, T};
use crate::{
    link::{ForegroundFrame, LinkError},
    maedeup::Banner,
};
use orch_contract::{LoginState, Scalar, SettingKey, SettingsView};
use serde_json::{Value, json};
use std::{
    env, fs,
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, TryRecvError},
    time::Instant,
};

#[derive(Default)]
pub(super) struct Known {
    view: Option<SettingsView>,
    reply: Option<Receiver<Result<Value, LinkError>>>,
    /// The settings were asked for since something could have changed them.
    pub read: bool,
    /// The question about desktop notifications may be put to the person.
    may_ask: bool,
    /// They have answered it.
    answered: bool,
}

impl Known {
    /// How many CLIs that orch can use are logged in, and of how many that is not known.
    fn logins(&self) -> Option<(usize, usize)> {
        let clis = &self.view.as_ref()?.clis;
        let usable = |login| {
            let clis = clis.iter().filter(|c| c.version.is_some());
            clis.filter(|c| c.adapter == "available" && c.login == login)
                .count()
        };
        (!clis.is_empty()).then(|| (usable(LoginState::Ok), usable(LoginState::Unknown)))
    }

    /// Whether desktop notifications are off and could be turned on.
    fn alerts_off(&self) -> bool {
        let rows = self.view.iter().flat_map(|v| &v.rows);
        rows.filter(|row| row.key == SettingKey::AlertsDesktop)
            .any(|row| row.value == Scalar::Bool(false) && row.disabled_reason.is_none())
    }
}

impl Operate {
    /// Ask the engine for its settings once, and again after a page that can have changed them.
    pub(super) fn follow_settings(&mut self) {
        if self.frame.is_none() {
            (self.known.view, self.known.reply, self.known.read) = (None, None, false);
        }
        if let Some(reply) = &self.known.reply {
            match reply.try_recv() {
                Err(TryRecvError::Empty) => {}
                answer => {
                    if let Ok(Ok(value)) = answer {
                        self.known.view = serde_json::from_value(value).ok();
                    }
                    self.known.reply = None;
                }
            }
        } else if self.frame.is_some()
            && !self.known.read
            && let Link::Live(watch) = &self.link
        {
            self.known.read = true;
            self.known.reply = watch.query("settings", json!({})).ok();
        }
        let waits = self.waiting_decisions() > 0;
        // One screen has one meaning for `y`, and that of a decision comes first (§26.11).
        let rows = self.snapshot().into_iter().flat_map(|s| &s.todo.decide_now);
        let taken = rows.flat_map(|row| &row.actions).any(|a| a.key == "y");
        let writable = self.frame.as_ref().is_some_and(ForegroundFrame::writable);
        let asks = self.known.may_ask && !self.known.answered && waits && !taken && writable;
        self.home.logins = self.known.logins();
        let l = self.locale();
        self.home.alerts = (asks && self.known.alerts_off()).then(|| Banner {
            text: T::AskAlerts.text(l).into(),
            key: T::AskAlertsKeys.text(l),
            closes: None,
            asks: true,
        });
    }

    /// The person's answer to the question about desktop notifications, if the home shows it.
    pub(super) fn answer_alerts(&mut self, yes: bool, now: Instant) {
        if yes {
            let params = P::SettingsSet {
                key: SettingKey::AlertsDesktop,
                value: Scalar::Bool(true),
            };
            self.run_step(Step::Send(Box::new(Request::alone(params))), now);
            // What was not sent can be answered again.
            self.known.answered = self.sent.is_some();
        } else {
            self.known.answered = true;
            self.tell(T::AlertsLater);
        }
    }

    /// Put the question about desktop notifications to the person once a decision waits. The
    /// caller knows whether they were asked before and whether a notification can reach them.
    pub fn ask_about_alerts(&mut self) {
        self.known.may_ask = true;
    }

    /// Whether they have answered it, so that nobody asks again.
    pub fn alerts_answered(&self) -> bool {
        self.known.answered
    }

    /// How many decisions wait for the person.
    pub fn waiting_decisions(&self) -> usize {
        self.snapshot().map_or(0, |s| s.todo.decide_now.len())
    }
}

/// `[alerts] tab_title_badge` of the person's control folder (§32.2). No setting of the contract
/// names it, so it is read where the person writes it, in the folder that also keeps the settings
/// of this screen. It is on unless it says otherwise.
pub(super) fn title_badge() -> bool {
    let root = env::var_os("ORCH_CONFIG_HOME").filter(|root| !root.is_empty());
    let home = || Some(PathBuf::from(env::var_os("HOME")?).join(".config/agent-orchestrator"));
    let root = root.map(PathBuf::from).or_else(home);
    let policy = root.and_then(|root| fs::read_to_string(root.join("control/policy.toml")).ok());
    policy.is_none_or(|policy| badge_in(&policy))
}

fn badge_in(policy: &str) -> bool {
    let table = policy.parse::<toml::Table>().ok();
    let badge = table.and_then(|t| t.get("alerts")?.get("tab_title_badge")?.as_bool());
    badge.unwrap_or(true)
}

/// Whether the engine's desktop notifications reach this person: it runs `osascript` or
/// `notify-send` on its own computer, and over SSH that is not the one in front of them.
pub(super) fn notifies() -> bool {
    let path = env::var_os("PATH").unwrap_or_default();
    let on_path = |name: &str| env::split_paths(&path).any(|dir| dir.join(name).is_file());
    can_notify(
        |name| env::var_os(name).is_some(),
        cfg!(target_os = "macos"),
        Path::new("/usr/bin/osascript").is_file(),
        on_path("notify-send"),
    )
}

fn can_notify(set: impl Fn(&str) -> bool, mac: bool, osascript: bool, notify_send: bool) -> bool {
    let far = set("SSH_CONNECTION") || set("SSH_TTY");
    let desktop = set("DISPLAY") || set("WAYLAND_DISPLAY");
    !far && if mac {
        osascript
    } else {
        desktop && notify_send
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_title_keeps_quiet_only_when_the_person_says_so() {
        assert!(!badge_in("[alerts]\ntab_title_badge = false\n"));
        for policy in [
            "[alerts]\ntab_title_badge = true\n",
            "[alerts]\n",
            "",
            "not toml [",
        ] {
            assert!(badge_in(policy), "{policy}");
        }
    }

    #[test]
    fn nobody_is_asked_about_notifications_that_cannot_reach_them() {
        let env = |names: &'static [&'static str]| move |name: &str| names.contains(&name);
        assert!(can_notify(env(&[]), true, true, false));
        assert!(!can_notify(env(&[]), true, false, true));
        assert!(!can_notify(env(&["SSH_CONNECTION"]), true, true, false));
        assert!(can_notify(env(&["DISPLAY"]), false, false, true));
        assert!(can_notify(env(&["WAYLAND_DISPLAY"]), false, false, true));
        assert!(!can_notify(env(&["DISPLAY"]), false, false, false));
        assert!(!can_notify(env(&[]), false, true, true));
        assert!(!can_notify(
            env(&["DISPLAY", "SSH_TTY"]),
            false,
            false,
            true
        ));
    }
}
