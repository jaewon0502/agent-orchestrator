//! The steps from foreground to unattended mode (DESIGN.md §23.2) and back, on the operating
//! system the manager runs on. A person confirms each step before it runs (§31 I2); how far
//! they went is kept in `setup.json`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread::JoinHandle;

use orch_contract::{
    DaemonBackend as _, Locale, MessageKey, MessageRef, Notification, Notifier, PromoteStep,
    PromoteStepState, Scalar, SecretStore as _, SecretsBackend, StepStatus,
};

use super::daemon::{Jobs, Services, job_env};
use super::notify::{Desktop, Render, Webhook};
use super::secrets::Secrets;
use super::{Commands, setup_file};
use orch_harness::Capability;

use crate::policy::schema::AlertsPolicy;
use crate::state::StatePaths;

/// The manager and the watchdog.
const JOBS: i64 = 2;

/// Finds a program of the person by its name.
pub type Find = dyn Fn(&str) -> Option<PathBuf> + Send + Sync;

/// The operating system around one manager.
pub struct Platform {
    pub paths: StatePaths,
    pub home: PathBuf,
    pub services: Services,
    pub commands: Arc<dyn Commands>,
    /// Where this system keeps the person's keys.
    pub backend: SecretsBackend,
    /// What starts this manager.
    pub manager: Vec<String>,
    /// What starts one look of the watchdog.
    pub watchdog: Vec<String>,
    /// `orch cred add`, which asks for a login or a value at the person's terminal.
    pub connect: Vec<String>,
    /// The environment the jobs' own is taken from.
    pub env: Vec<(String, String)>,
    /// The CLIs this program has an adapter for.
    pub clis: Vec<Capability>,
    /// Where the person's CLI of that name is.
    pub find: Arc<Find>,
    /// Gives the text of a message for a notice.
    pub render: Arc<Render>,
}

impl Platform {
    /// The jobs under `prefix`. `env` is for writing them only: they can be looked at and taken
    /// away from any shell.
    fn jobs(&self, prefix: String, env: BTreeMap<String, String>) -> Jobs<'_> {
        Jobs::new(
            self.services,
            &*self.commands,
            &self.paths,
            &self.home,
            prefix,
            env,
        )
    }

    /// Write the two background jobs and have the system start them (step 1).
    ///
    /// # Errors
    /// What went wrong, for the manager's log.
    pub fn register(&self) -> Result<(), String> {
        let prefix = setup_file::label_prefix(&self.paths, &*self.commands)
            .map_err(|e| format!("cannot write setup.json: {}", e.kind()))?;
        let mut jobs = self.jobs(prefix, job_env(self.env.iter().cloned())?);
        let specs = jobs.specs(self.manager.clone(), self.watchdog.clone());
        specs.iter().try_for_each(|spec| jobs.install(spec))
    }

    /// Whether both jobs are written and the system knows them.
    #[must_use]
    pub fn registered(&self) -> bool {
        setup_file::stored_prefix(&self.paths)
            .and_then(|prefix| self.jobs(prefix, BTreeMap::new()).status().ok())
            .is_some_and(|status| status.installed)
    }

    /// Take the jobs away and forget the steps: the person went back to foreground mode.
    ///
    /// # Errors
    /// What went wrong, for the manager's log.
    pub fn demote(&self) -> Result<(), String> {
        if let Some(prefix) = setup_file::stored_prefix(&self.paths) {
            self.jobs(prefix, BTreeMap::new()).uninstall()?;
        }
        setup_file::forget_steps(&self.paths)
            .map_err(|e| format!("cannot write setup.json: {}", e.kind()))
    }

    /// Send `told` through the channels the person turned on, on a thread of its own: a
    /// webhook can take seconds.
    #[must_use]
    pub fn tell(
        &self,
        policy: &AlertsPolicy,
        locale: Locale,
        told: Vec<Notification>,
    ) -> Option<JoinHandle<()>> {
        let mut channels: Vec<Box<dyn Notifier + Send>> = Vec::new();
        if policy.desktop {
            channels.push(Box::new(Desktop {
                services: self.services,
                commands: Arc::clone(&self.commands),
                render: Arc::clone(&self.render),
                locale,
            }));
        }
        if !policy.webhook_url_keychain_ref.is_empty() {
            channels.push(Box::new(
                self.webhook(&policy.webhook_url_keychain_ref, locale),
            ));
        }
        if told.is_empty() || channels.is_empty() {
            return None;
        }
        Some(std::thread::spawn(move || {
            for channel in &mut channels {
                for n in &told {
                    if !channel.send(n) {
                        eprintln!("notice not sent: {}", channel.kind());
                        break;
                    }
                }
            }
        }))
    }

    fn webhook(&self, account: &str, locale: Locale) -> Webhook {
        Webhook {
            commands: Arc::clone(&self.commands),
            secrets: self.secrets(),
            account: account.to_owned(),
            render: Arc::clone(&self.render),
            locale,
        }
    }

    /// Send one notice to the address kept under `account` (step 4), and whether it arrived.
    /// `None` when none is kept.
    ///
    /// # Errors
    /// `setup.json` cannot be written.
    pub fn try_webhook(&self, account: &str, locale: Locale) -> std::io::Result<Option<bool>> {
        let mut hook = self.webhook(account, locale);
        let Some(channel) = hook.channel() else {
            return Ok(None);
        };
        let test = Notification {
            title: message(MessageKey::OnboardPromoteStepWebhook, &[]),
            item_id: String::new(),
            level: orch_contract::Level::Info,
        };
        let sent = hook.send(&test);
        if sent {
            setup_file::record_channel(&self.paths, channel)?;
        }
        Ok(Some(sent))
    }

    /// Where the person's keys are kept.
    #[must_use]
    pub fn secrets(&self) -> Secrets {
        Secrets::with_backend(self.backend, &self.paths, Arc::clone(&self.commands))
    }

    /// Mask the person's kept values from now on in all this process writes and shows
    /// (§6.4): those `orch cred add` stored and the webhook address `[alerts]` names. What is
    /// given back says of each one that could not be read why, without its value.
    pub fn mask_kept(&self, webhook: &str) -> Vec<String> {
        let secrets = self.secrets();
        let stored = setup_file::credentials(&self.paths);
        let read: Vec<_> = stored
            .iter()
            .map(|(kind, _)| kind.as_str())
            .chain((!webhook.is_empty()).then_some(webhook))
            .map(|account| secrets.read(account))
            .collect();
        crate::redact::register(read.iter().flatten().map(String::as_str));
        read.into_iter().filter_map(Result::err).collect()
    }

    /// Whether a person finished the promotion and has not gone back since.
    #[must_use]
    pub fn promoted(&self) -> bool {
        setup_file::step(&self.paths, PromoteStep::Finish) == StepStatus::Ok
    }

    /// Whether a person had the jobs registered, whatever came of it, and the promotion was not
    /// taken back since.
    #[must_use]
    pub fn promoting(&self) -> bool {
        setup_file::step(&self.paths, PromoteStep::Daemon) != StepStatus::Pending
    }

    /// The last thing a manager does: a job that was taken away is not started again.
    pub fn leave(&self) {
        if let Some(prefix) = setup_file::stored_prefix(&self.paths) {
            self.jobs(prefix, BTreeMap::new()).leave();
        }
    }

    /// Run `step`, which a person confirmed, and keep what it came to. `found` is what the
    /// caller saw of it: whether the person's Claude login works, or whether the test notice
    /// arrived. [`PromoteStep::Finish`] only closes the list: the caller has changed the run
    /// mode.
    ///
    /// # Errors
    /// `setup.json` cannot be written.
    pub fn run(&self, step: PromoteStep, found: bool) -> std::io::Result<()> {
        let status = match step {
            PromoteStep::Daemon => match self.register() {
                Ok(()) => StepStatus::Ok,
                Err(why) => {
                    eprintln!("background jobs: {why}");
                    StepStatus::Failed
                }
            },
            // A login that works needs no token (§23.2 step 2).
            PromoteStep::SetupToken if found => StepStatus::Skipped,
            PromoteStep::Webhook if found => StepStatus::Ok,
            PromoteStep::SetupToken | PromoteStep::Webhook => StepStatus::Failed,
            PromoteStep::Finish => {
                for (other, status) in setup_file::steps(&self.paths) {
                    if status == StepStatus::Pending {
                        setup_file::record_step(&self.paths, other, StepStatus::Skipped)?;
                    }
                }
                StepStatus::Ok
            }
            _ => StepStatus::Skipped,
        };
        setup_file::record_step(&self.paths, step, status)
    }

    /// Every step as it stands, in the wizard's order.
    #[must_use]
    pub fn steps(&self) -> Vec<PromoteStepState> {
        setup_file::steps(&self.paths)
            .into_iter()
            .map(|(step, status)| PromoteStepState {
                step,
                status,
                detail: self.detail(step, status),
            })
            .collect()
    }

    fn detail(&self, step: PromoteStep, status: StepStatus) -> Option<MessageRef> {
        match (step, status) {
            (PromoteStep::Daemon, _) => {
                let key = match self.services {
                    Services::Launchd => MessageKey::OnboardPromoteDaemonLaunchd,
                    // Whether lingering is on is systemd's to say; the hint costs nothing.
                    Services::Systemd => MessageKey::OnboardPromoteDaemonSystemdLinger,
                };
                Some(message(key, &[("jobs", Scalar::Int(JOBS))]))
            }
            (PromoteStep::SetupToken, StepStatus::Skipped) => {
                Some(message(MessageKey::OnboardPromoteSetupTokenLoginOk, &[]))
            }
            (PromoteStep::Remote, StepStatus::Skipped) => {
                Some(message(MessageKey::OnboardPromoteRemoteLater, &[]))
            }
            (PromoteStep::Webhook, StepStatus::Ok) => {
                let key = match self.secrets().kind() {
                    SecretsBackend::Keychain => MessageKey::OnboardPromoteWebhookTestedKeychain,
                    _ => MessageKey::OnboardPromoteWebhookTestedFile,
                };
                let channel = setup_file::channel(&self.paths)?;
                Some(message(key, &[("channel", Scalar::Str(channel))]))
            }
            // `orch cred add webhook` comes first.
            (PromoteStep::Webhook, StepStatus::Pending) => {
                let key = match self.secrets().kind() {
                    SecretsBackend::Keychain => MessageKey::OnboardPromoteWebhookKeychain,
                    _ => MessageKey::OnboardPromoteWebhookFile,
                };
                Some(message(key, &[]))
            }
            (PromoteStep::Finish, StepStatus::Ok) => {
                Some(message(MessageKey::OnboardPromoteFinishUnattended, &[]))
            }
            _ => None,
        }
    }
}

fn message(key: MessageKey, args: &[(&str, Scalar)]) -> MessageRef {
    MessageRef {
        key,
        args: args
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
        text_args: BTreeMap::new(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::Ran;
    use super::super::tests::{Recorded, ok};
    use super::*;
    use std::path::Path;

    pub(crate) fn platform(root: &Path, commands: Arc<dyn Commands>) -> Platform {
        let words = |w: &[&str]| w.iter().map(|w| (*w).to_owned()).collect();
        Platform {
            paths: StatePaths::new(root),
            home: root.join("home"),
            services: Services::Launchd,
            commands,
            backend: SecretsBackend::Keychain,
            manager: words(&["/opt/orch", "__manager", "--resident-local", "R1", "/py"]),
            watchdog: words(&["/opt/orch", "__manager", "--watch"]),
            connect: words(&["/opt/orch", "cred", "add"]),
            env: vec![("PATH".to_owned(), "/bin".to_owned())],
            clis: Vec::new(),
            find: Arc::new(|_| None),
            render: Arc::new(|m, _| m.key.as_str().to_owned()),
        }
    }

    /// launchctl that loads and knows every job, or none.
    pub(crate) fn launchctl(works: bool) -> Arc<Recorded> {
        Arc::new(Recorded::new(move |argv| {
            if works && argv.first() == Some(&"/bin/launchctl") {
                ok("pid = 5\n")
            } else {
                Ran::default()
            }
        }))
    }

    #[test]
    fn each_step_is_kept_and_finishing_skips_what_is_left() {
        let dir = tempfile::tempdir().unwrap();
        let mut platform = platform(dir.path(), launchctl(true));
        let status =
            |p: &Platform| -> Vec<StepStatus> { p.steps().iter().map(|s| s.status).collect() };
        use StepStatus::{Ok as Done, Pending, Skipped};
        assert_eq!(status(&platform), [Pending; 5]);
        assert!(!platform.registered());
        platform.run(PromoteStep::Daemon, true).unwrap();
        platform.run(PromoteStep::SetupToken, true).unwrap();
        assert!(platform.registered());
        assert_eq!(
            status(&platform),
            [Done, Skipped, Pending, Pending, Pending]
        );
        assert!(!platform.promoted());
        platform.run(PromoteStep::Finish, true).unwrap();
        assert_eq!(status(&platform), [Done, Skipped, Skipped, Skipped, Done]);
        assert!(platform.promoted());

        // A shell with a value that no job may hold writes no job, but it can take them away.
        let refused = ("ORCH_NOTE".to_owned(), "two\nlines".to_owned());
        platform.env.push(refused);
        assert!(platform.register().is_err() && platform.registered());
        platform.demote().unwrap();
        assert_eq!(status(&platform), [Pending; 5]);
        assert!(!platform.registered());
    }

    #[test]
    fn a_kept_value_that_cannot_be_read_is_named_without_its_value() {
        let dir = tempfile::tempdir().unwrap();
        let platform = platform(dir.path(), launchctl(true));
        assert!(platform.mask_kept("").is_empty());
        setup_file::record_credential(&platform.paths, "openai-api", 1.0).unwrap();
        let unread = platform.mask_kept("webhook");
        assert_eq!(unread.len(), 2);
        assert!(unread[0].contains("openai-api") && unread[1].contains("webhook"));
    }

    /// The address is a secret: neither the file of the steps nor an argument has it.
    #[test]
    fn a_webhook_is_tested_and_its_service_named() {
        let dir = tempfile::tempdir().unwrap();
        let kept = std::sync::Arc::new(std::sync::Mutex::new(None::<&str>));
        let value = Arc::clone(&kept);
        let code = Arc::new(std::sync::Mutex::new("302"));
        let answer = Arc::clone(&code);
        let tools = Arc::new(Recorded::new(move |argv| match argv {
            ["/usr/bin/security", ..] => value.lock().unwrap().map_or(Ran::default(), ok),
            ["/usr/bin/curl", ..] => ok(answer.lock().unwrap().as_ref()),
            _ => Ran::default(),
        }));
        let platform = platform(dir.path(), tools.clone());
        assert_eq!(platform.try_webhook("webhook", Locale::En).unwrap(), None);
        *kept.lock().unwrap() = Some("https://discord.com/api/webhooks/1/private-part");
        // Nothing arrives where the service only points elsewhere.
        assert_eq!(
            platform.try_webhook("webhook", Locale::En).unwrap(),
            Some(false)
        );
        *code.lock().unwrap() = "204";
        assert_eq!(
            platform.try_webhook("webhook", Locale::En).unwrap(),
            Some(true)
        );
        platform.run(PromoteStep::Webhook, true).unwrap();
        let step = &platform.steps()[3];
        assert_eq!(step.status, StepStatus::Ok);
        let detail = step.detail.as_ref().unwrap();
        assert_eq!(detail.key, MessageKey::OnboardPromoteWebhookTestedKeychain);
        assert_eq!(detail.args["channel"], Scalar::Str("discord".to_owned()));
        assert!(tools.taken().iter().all(|c| !c.contains("private-part")));
        let file = std::fs::read_to_string(dir.path().join("setup.json")).unwrap();
        assert!(!file.contains("private-part"));
    }

    #[test]
    fn jobs_that_do_not_start_and_a_missing_login_are_failed_steps() {
        let dir = tempfile::tempdir().unwrap();
        let platform = platform(dir.path(), launchctl(false));
        platform.run(PromoteStep::Daemon, false).unwrap();
        platform.run(PromoteStep::SetupToken, false).unwrap();
        let steps = platform.steps();
        assert_eq!(steps[0].status, StepStatus::Failed);
        assert_eq!(steps[1].status, StepStatus::Failed);
        assert!(!platform.registered());
    }
}
