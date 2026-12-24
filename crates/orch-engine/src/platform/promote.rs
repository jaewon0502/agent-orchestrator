//! The steps from foreground to unattended mode (DESIGN.md §23.2) and back, on the operating
//! system the manager runs on. A person confirms each step before it runs (§31 I2); how far
//! they went is kept in `setup.json`.

use std::path::PathBuf;
use std::sync::Arc;
use std::thread::JoinHandle;

use orch_contract::{
    DaemonBackend as _, Locale, MessageKey, MessageRef, Notification, Notifier, PromoteStep,
    PromoteStepState, Scalar, StepStatus,
};

use super::daemon::{Jobs, Services, job_env};
use super::notify::{Desktop, Render, Webhook};
use super::secrets::Secrets;
use super::{Commands, setup_file};
use crate::policy::schema::AlertsPolicy;
use crate::state::StatePaths;

/// The manager and the watchdog.
const JOBS: i64 = 2;

/// The operating system around one manager.
pub struct Platform {
    pub paths: StatePaths,
    pub home: PathBuf,
    pub services: Services,
    pub commands: Arc<dyn Commands>,
    /// What starts this manager.
    pub manager: Vec<String>,
    /// What starts one look of the watchdog.
    pub watchdog: Vec<String>,
    /// The environment the jobs' own is taken from.
    pub env: Vec<(String, String)>,
    /// Gives the text of a message for a notice.
    pub render: Arc<Render>,
}

impl Platform {
    fn jobs(&self, prefix: String) -> Result<Jobs<'_>, String> {
        let env = job_env(self.env.iter().cloned())?;
        Ok(Jobs::new(
            self.services,
            &*self.commands,
            &self.paths,
            &self.home,
            prefix,
            env,
        ))
    }

    /// Write the two background jobs and have the system start them (step 1).
    ///
    /// # Errors
    /// What went wrong, for the manager's log.
    pub fn register(&self) -> Result<(), String> {
        let prefix = setup_file::label_prefix(&self.paths, &*self.commands)
            .map_err(|e| format!("cannot write setup.json: {}", e.kind()))?;
        let mut jobs = self.jobs(prefix)?;
        let specs = jobs.specs(self.manager.clone(), self.watchdog.clone());
        specs.iter().try_for_each(|spec| jobs.install(spec))
    }

    /// Whether both jobs are written and the system knows them.
    #[must_use]
    pub fn registered(&self) -> bool {
        setup_file::stored_prefix(&self.paths)
            .and_then(|prefix| self.jobs(prefix).ok())
            .and_then(|jobs| jobs.status().ok())
            .is_some_and(|status| status.installed)
    }

    /// Take the jobs away and forget the steps: the person went back to foreground mode.
    ///
    /// # Errors
    /// What went wrong, for the manager's log.
    pub fn demote(&self) -> Result<(), String> {
        if let Some(prefix) = setup_file::stored_prefix(&self.paths) {
            self.jobs(prefix)?.uninstall()?;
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
            channels.push(Box::new(self.webhook(policy, locale)));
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

    fn webhook(&self, policy: &AlertsPolicy, locale: Locale) -> Webhook {
        Webhook {
            commands: Arc::clone(&self.commands),
            secrets: self.secrets(),
            account: policy.webhook_url_keychain_ref.clone(),
            render: Arc::clone(&self.render),
            locale,
        }
    }

    /// Where the person's keys are kept.
    #[must_use]
    pub fn secrets(&self) -> Secrets {
        Secrets::new(&self.paths, Arc::clone(&self.commands))
    }

    /// Whether a person finished the promotion and has not gone back since.
    #[must_use]
    pub fn promoted(&self) -> bool {
        setup_file::step(&self.paths, PromoteStep::Finish) == StepStatus::Ok
    }

    /// The last thing a manager does: a job that was taken away is not started again.
    pub fn leave(&self) {
        if let Some(prefix) = setup_file::stored_prefix(&self.paths)
            && let Ok(jobs) = self.jobs(prefix)
        {
            jobs.leave();
        }
    }

    /// Run `step`, which a person confirmed, and keep what it came to. `login` is whether the
    /// person's Claude login works. [`PromoteStep::Finish`] only closes the list: the caller
    /// has changed the run mode.
    ///
    /// # Errors
    /// `setup.json` cannot be written.
    pub fn run(&self, step: PromoteStep, login: bool) -> std::io::Result<()> {
        let status = match step {
            PromoteStep::Daemon => match self.register() {
                Ok(()) => StepStatus::Ok,
                Err(why) => {
                    eprintln!("background jobs: {why}");
                    StepStatus::Failed
                }
            },
            // A login that works needs no token (§23.2 step 2).
            PromoteStep::SetupToken if login => StepStatus::Skipped,
            PromoteStep::SetupToken => StepStatus::Failed,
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
        let message = |key, args: &[(&str, Scalar)]| MessageRef {
            key,
            args: args
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect(),
            text_args: std::collections::BTreeMap::new(),
        };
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
            (PromoteStep::Finish, StepStatus::Ok) => {
                Some(message(MessageKey::OnboardPromoteFinishUnattended, &[]))
            }
            _ => None,
        }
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
            manager: words(&["/opt/orch", "__manager", "--resident-local", "R1", "/py"]),
            watchdog: words(&["/opt/orch", "__manager", "--watch"]),
            env: vec![("PATH".to_owned(), "/bin".to_owned())],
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
        let platform = platform(dir.path(), launchctl(true));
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

        platform.demote().unwrap();
        assert_eq!(status(&platform), [Pending; 5]);
        assert!(!platform.registered());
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
