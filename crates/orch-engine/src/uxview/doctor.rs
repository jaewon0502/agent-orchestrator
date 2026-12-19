//! Doctor report and onboarding blocker synthesis (DESIGN.md §22.4, §23.1, §27.10, U5).
//!
//! Turns probe results (`clis`, `docker`, `git_ok`, loose secrets accounts, limits, personal
//! skills, idle rules) into a [`DoctorReport`] whose `findings` follow [`DOCTOR_CHECKS`] order
//! (severity high → warn → info, then check table order, then `clis` order) and whose
//! high-severity actionable findings map 1:1 to onboarding [`Blocker`] rows.

use std::collections::{BTreeMap, BTreeSet};

use orch_contract::{
    Blocker, CliDetect, DOCTOR_CHECKS, DockerDetect, DoctorFinding, DoctorReport, Level, LimitRow,
    LoginState, MessageKey, MessageRef, PersonalSkill, Scalar,
};

use crate::gitops::{MIN_GIT_VERSION, fmt_version};

/// Inputs collected by an `orch doctor` run or onboarding probe.
#[derive(Clone, Debug)]
pub struct DoctorInputs {
    pub at: f64,
    pub clis: Vec<CliDetect>,
    pub docker: DockerDetect,
    pub git_ok: bool,
    /// Account names whose secrets files have loose permissions (§23.1, §27.11).
    pub loose_secret_accounts: Vec<String>,
    pub limits: Vec<LimitRow>,
    pub skills: Vec<PersonalSkill>,
    pub idle_rules: Vec<String>,
}

fn msg(key: MessageKey, args: &[(&str, Scalar)]) -> MessageRef {
    MessageRef {
        key,
        args: args
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect::<BTreeMap<_, _>>(),
        text_args: BTreeMap::new(),
    }
}

fn finding(
    code: &str,
    subject: Option<String>,
    message_key: MessageKey,
    fix_key: Option<MessageKey>,
    args: &[(&str, Scalar)],
) -> DoctorFinding {
    let check = DOCTOR_CHECKS
        .iter()
        .find(|c| c.code == code)
        .expect("doctor finding code exists in DOCTOR_CHECKS");
    debug_assert_eq!(fix_key.is_some(), check.has_fix);
    DoctorFinding {
        code: code.to_owned(),
        level: check.level,
        subject,
        message: msg(message_key, args),
        fix: fix_key.map(|k| msg(k, args)),
    }
}

fn is_available(cli: &CliDetect) -> bool {
    cli.adapter == "available"
}

fn has_usable_route(cli: &CliDetect) -> bool {
    is_available(cli)
        && match cli.login {
            LoginState::Ok | LoginState::NotNeeded => cli.credential != "missing",
            LoginState::Unknown => matches!(cli.credential.as_str(), "ok" | "expiring"),
            _ => false,
        }
}

/// Derive ordered [`DoctorFinding`] rows from probe outputs, following [`DOCTOR_CHECKS`] order.
#[must_use]
pub fn findings(
    clis: &[CliDetect],
    docker: &DockerDetect,
    git_ok: bool,
    loose_secret_accounts: &[String],
) -> Vec<DoctorFinding> {
    let mut out = Vec::new();
    let any_available = clis.iter().any(is_available);
    let any_usable = clis.iter().any(has_usable_route);

    // 1. no_cli (High, fix)
    if !any_available {
        out.push(finding(
            "no_cli",
            None,
            MessageKey::OnboardCheckNoCli,
            Some(MessageKey::OnboardFixNoCli),
            &[],
        ));
    }

    // 2. no_route (High, fix)
    if any_available && !any_usable {
        out.push(finding(
            "no_route",
            None,
            MessageKey::OnboardCheckNoRoute,
            Some(MessageKey::OnboardFixNoRoute),
            &[],
        ));
    }

    // 3. git_missing (High, fix)
    if !git_ok {
        let min = Scalar::Str(fmt_version(MIN_GIT_VERSION));
        out.push(finding(
            "git_missing",
            None,
            MessageKey::OnboardCheckGitMissing,
            Some(MessageKey::OnboardFixGitMissing),
            &[("min_version", min)],
        ));
    }

    // 4. secrets_perms (High, fix; per unique non-empty account)
    let mut seen_accounts = BTreeSet::new();
    for account in loose_secret_accounts {
        let trimmed = account.trim();
        if !trimmed.is_empty() && seen_accounts.insert(trimmed.to_owned()) {
            let arg = Scalar::Str(trimmed.to_owned());
            out.push(finding(
                "secrets_perms",
                None,
                MessageKey::OnboardCheckSecretsPerms,
                Some(MessageKey::OnboardFixSecretsPerms),
                &[("account", arg)],
            ));
        }
    }

    // 5. login_missing (Warn, fix; per available CLI in clis order)
    for cli in clis {
        if is_available(cli) && (cli.login == LoginState::Missing || cli.credential == "missing") {
            let h = Scalar::Str(cli.harness.clone());
            out.push(finding(
                "login_missing",
                Some(cli.harness.clone()),
                MessageKey::OnboardCheckLoginMissing,
                Some(MessageKey::OnboardFixLoginMissing),
                &[("harness", h)],
            ));
        }
    }

    // 6. credential_expiring (Warn, fix; per available CLI in clis order)
    for cli in clis {
        if is_available(cli) && cli.credential == "expiring" {
            let h = Scalar::Str(cli.harness.clone());
            out.push(finding(
                "credential_expiring",
                Some(cli.harness.clone()),
                MessageKey::OnboardCheckCredentialExpiring,
                Some(MessageKey::OnboardFixCredentialExpiring),
                &[("harness", h)],
            ));
        }
    }

    // 7. cli_untested (Warn, no fix; per available untested CLI with a version string)
    for cli in clis {
        if is_available(cli)
            && !cli.tested
            && let Some(version) = &cli.version
        {
            out.push(finding(
                "cli_untested",
                Some(cli.harness.clone()),
                MessageKey::OnboardCheckCliUntested,
                None,
                &[
                    ("harness", Scalar::Str(cli.harness.clone())),
                    ("version", Scalar::Str(version.clone())),
                ],
            ));
        }
    }

    // 8. cli_detect_only (Info, no fix; per detect-only CLI in clis order)
    for cli in clis {
        if cli.adapter == "detect_only" {
            out.push(finding(
                "cli_detect_only",
                Some(cli.harness.clone()),
                MessageKey::OnboardCheckCliDetectOnly,
                None,
                &[("harness", Scalar::Str(cli.harness.clone()))],
            ));
        }
    }

    // 9. docker_unavailable (Info, no fix)
    if !docker.installed || !docker.running {
        out.push(finding(
            "docker_unavailable",
            None,
            MessageKey::OnboardCheckDockerUnavailable,
            None,
            &[],
        ));
    }

    out
}

/// Build the complete [`DoctorReport`] for `ux_query("doctor")`.
#[must_use]
pub fn doctor_report(inputs: DoctorInputs) -> DoctorReport {
    let findings = findings(
        &inputs.clis,
        &inputs.docker,
        inputs.git_ok,
        &inputs.loose_secret_accounts,
    );
    DoctorReport {
        at: inputs.at,
        clis: inputs.clis,
        docker: inputs.docker,
        git_ok: inputs.git_ok,
        limits: inputs.limits,
        skills: inputs.skills,
        idle_rules: inputs.idle_rules,
        findings,
    }
}

/// Extract onboarding [`Blocker`] entries from [`DoctorFinding`] rows (all `High` findings with
/// a `fix`, preserving order).
#[must_use]
pub fn blockers(findings: &[DoctorFinding]) -> Vec<Blocker> {
    findings
        .iter()
        .filter_map(|f| {
            if f.level != Level::High {
                return None;
            }
            Some(Blocker {
                code: f.code.clone(),
                message: f.message.clone(),
                fix: f.fix.clone()?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_contract::QuotaSource;

    fn cli(harness: &str, adapter: &str, login: LoginState, credential: &str) -> CliDetect {
        CliDetect {
            harness: harness.to_owned(),
            path_display: Some(format!("/usr/local/bin/{harness}")),
            version: Some("1.0.0".to_owned()),
            tested: true,
            adapter: adapter.to_owned(),
            login,
            credential: credential.to_owned(),
            model_tiers: Some(2),
            quota_source: QuotaSource::Passive,
            catalog_source: "observed".to_owned(),
        }
    }

    fn docker(installed: bool, running: bool) -> DockerDetect {
        DockerDetect {
            installed,
            running,
            version: installed.then(|| "27.1.1".to_owned()),
            memory_gib: running.then_some(8.0),
        }
    }

    #[test]
    fn clean_environment_produces_zero_findings_and_zero_blockers() {
        let clis = vec![cli("claude", "available", LoginState::Ok, "ok")];
        let found = findings(&clis, &docker(true, true), true, &[]);
        assert!(found.is_empty(), "{found:?}");
        assert!(blockers(&found).is_empty());
    }

    #[test]
    fn all_nine_doctor_checks_emit_in_contract_order_with_exact_args() {
        // Case A: no available CLI -> no_cli + git_missing + secrets_perms + cli_detect_only + docker_unavailable
        let detect_only = vec![cli("gemini", "detect_only", LoginState::Unknown, "unknown")];
        let f_no_cli = findings(
            &detect_only,
            &docker(false, false),
            false,
            &["acct-a".into(), "acct-a".into(), " ".into()],
        );
        let codes: Vec<&str> = f_no_cli.iter().map(|f| f.code.as_str()).collect();
        assert_eq!(
            codes,
            vec![
                "no_cli",
                "git_missing",
                "secrets_perms",
                "cli_detect_only",
                "docker_unavailable",
            ]
        );
        assert_eq!(
            f_no_cli[1].message.args.get("min_version"),
            Some(&Scalar::Str(fmt_version(MIN_GIT_VERSION)))
        );
        assert_eq!(
            blockers(&f_no_cli)
                .iter()
                .map(|b| b.code.as_str())
                .collect::<Vec<_>>(),
            vec!["no_cli", "git_missing", "secrets_perms"]
        );

        // Case B: available CLIs with missing login, expiring credential, untested version -> no_route + warns
        let mut c1 = cli("claude", "available", LoginState::Missing, "missing");
        c1.tested = false;
        let c2 = cli("codex", "available", LoginState::Missing, "expiring");
        let f_no_route = findings(&[c1, c2], &docker(true, true), true, &[]);
        let codes: Vec<(&str, Option<&str>)> = f_no_route
            .iter()
            .map(|f| (f.code.as_str(), f.subject.as_deref()))
            .collect();
        assert_eq!(
            codes,
            vec![
                ("no_route", None),
                ("login_missing", Some("claude")),
                ("login_missing", Some("codex")),
                ("credential_expiring", Some("codex")),
                ("cli_untested", Some("claude")),
            ]
        );
    }

    #[test]
    fn unknown_login_with_valid_or_expiring_credential_is_not_blocked_as_no_route() {
        let ok_unknown = vec![cli("claude", "available", LoginState::Unknown, "ok")];
        let found = findings(&ok_unknown, &docker(true, true), true, &[]);
        assert!(found.is_empty(), "{found:?}");
        assert!(blockers(&found).is_empty());

        let expiring_unknown = vec![cli("claude", "available", LoginState::Unknown, "expiring")];
        let found = findings(&expiring_unknown, &docker(true, true), true, &[]);
        let codes: Vec<&str> = found.iter().map(|f| f.code.as_str()).collect();
        assert_eq!(codes, vec!["credential_expiring"]);
        assert!(blockers(&found).is_empty());

        let missing = vec![cli("claude", "available", LoginState::Missing, "missing")];
        let found = findings(&missing, &docker(true, true), true, &[]);
        assert_eq!(
            blockers(&found)
                .iter()
                .map(|b| b.code.as_str())
                .collect::<Vec<_>>(),
            vec!["no_route"]
        );
    }
}
