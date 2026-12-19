//! Onboarding detection report and route proposal synthesis (DESIGN.md §23.1, §27.10).
//!
//! Combines CLI probe results, Docker/Git/Python availability, platform and terminal metadata,
//! and folder classification (`phase0::folder`) into a [`DetectReport`] whose onboarding
//! proposal, blockers, and warnings satisfy every invariant checked by `orch-tui`
//! (`link::inspect`).

use std::collections::{BTreeMap, BTreeSet};

use orch_contract::{
    ApprovalMode, Blocker, CliDetect, DetectReport, DockerDetect, FolderInfo, JudgeDiversity,
    Locale, LoginState, MessageKey, MessageRef, OnboardProposal, PlatformInfo, RouteProposal,
    RunMode, Scalar, SecretsBackend, TerminalInfo,
};

use crate::uxview::doctor;

/// Default human reserve percentage proposed during onboarding (DESIGN.md §26.1).
pub const DEFAULT_HUMAN_RESERVE_PCT: i64 = 20;

/// Inputs needed to synthesize a [`DetectReport`].
#[derive(Clone, Debug)]
pub struct DetectInputs {
    pub at: f64,
    pub clis: Vec<CliDetect>,
    pub docker: DockerDetect,
    pub git_ok: bool,
    pub python_ok: bool,
    pub platform: PlatformInfo,
    pub terminal: TerminalInfo,
    pub folder: FolderInfo,
    pub locale: Locale,
    /// Account names whose secrets files have loose permissions (§23.1, §27.11).
    pub loose_secret_accounts: Vec<String>,
    /// True when the command is running inside an agent-controlled terminal (§22.3).
    pub agent_terminal: bool,
    /// Adapter compatibility version specs or minimum floors keyed by harness name
    /// (e.g., `"claude" -> ">=2.1.336,<=2.1.337"` from `Capability::tested_versions`).
    pub tested_version_specs: BTreeMap<String, String>,
}

/// Detect host platform metadata without invoking external commands.
#[must_use]
pub fn detect_platform() -> PlatformInfo {
    let os = std::env::consts::OS;
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        other => other,
    };
    let apple_silicon = os == "macos" && arch == "arm64";
    let gpu = if apple_silicon { "mps" } else { "none" };
    let secrets_backend = if os == "macos" {
        SecretsBackend::Keychain
    } else {
        SecretsBackend::File0600
    };
    let daemon_backend = if os == "macos" {
        "launchd"
    } else {
        "systemd_user"
    };
    PlatformInfo {
        os: os.to_owned(),
        arch: arch.to_owned(),
        apple_silicon,
        gpu: gpu.to_owned(),
        secrets_backend,
        daemon_backend: daemon_backend.to_owned(),
    }
}

/// Classify terminal capabilities and mouse-selection bypass hint from environment values.
#[must_use]
pub fn detect_terminal(
    term_program: Option<&str>,
    colorterm: Option<&str>,
    os: &str,
) -> TerminalInfo {
    let program = term_program
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let select_bypass = match program.as_deref() {
        Some("Apple_Terminal") => MessageKey::OnboardSelectBypassTerminalApp,
        Some("iTerm.app") => MessageKey::OnboardSelectBypassIterm2,
        Some("WezTerm" | "ghostty" | "kitty" | "Alacritty" | "vscode" | "tmux") => {
            MessageKey::OnboardSelectBypassShiftDrag
        }
        _ => MessageKey::OnboardSelectBypassUnknown,
    };
    let colorterm_truecolor = colorterm.is_some_and(|v| {
        let lower = v.to_ascii_lowercase();
        lower.contains("truecolor") || lower.contains("24bit")
    });
    let program_truecolor = matches!(
        program.as_deref(),
        Some("iTerm.app" | "WezTerm" | "ghostty" | "kitty" | "Alacritty" | "vscode")
    );
    let truecolor = colorterm_truecolor || program_truecolor;
    let clipboard = if os == "macos" { "native" } else { "osc52" };
    TerminalInfo {
        program,
        truecolor,
        clipboard: clipboard.to_owned(),
        select_bypass,
    }
}

/// Extract the minimum supported version floor from an adapter compatibility policy spec
/// (such as `">=2.1.336,<=2.1.337"` or `"==0.175.0"`, or a plain `"2.1.336"` floor).
///
/// Returns `None` when the policy carries no inclusive lower bound (`>=` / `==` / plain version).
#[must_use]
pub fn min_version_from_spec(spec: &str) -> Option<String> {
    let mut floor: Option<((u64, u64, u64), String)> = None;
    for raw_clause in spec.split(',') {
        let clause = raw_clause.trim();
        if clause.is_empty() {
            continue;
        }
        let candidate = if let Some(rest) = clause.strip_prefix(">=") {
            rest.trim()
        } else if let Some(rest) = clause.strip_prefix("==") {
            rest.trim()
        } else if !clause.starts_with(['<', '>', '!', '~']) {
            clause
        } else {
            continue;
        };
        let Some(parsed) = parse_version_tuple(candidate) else {
            continue;
        };
        let canonical = format!("{}.{}.{}", parsed.0, parsed.1, parsed.2);
        if floor.as_ref().is_none_or(|(best, _)| parsed > *best) {
            floor = Some((parsed, canonical));
        }
    }
    floor.map(|(_, ver)| ver)
}

fn parse_version_tuple(raw: &str) -> Option<(u64, u64, u64)> {
    let mut parts = raw.trim().split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next()?.parse().ok()?;
    let patch: u64 = match parts.next() {
        Some(p) => p.parse().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Synthesize an [`OnboardProposal`] from detected CLIs, preferred locale, and adapter
/// compatibility version policies (`harness -> tested_versions` spec or minimum version).
#[must_use]
pub fn propose_onboarding(
    clis: &[CliDetect],
    locale: Locale,
    tested_version_specs: &BTreeMap<String, String>,
) -> OnboardProposal {
    let usable: Vec<&CliDetect> = clis.iter().filter(|cli| is_usable_cli(cli)).collect();
    let mut warnings = Vec::new();
    let (routes, judge_diversity) = if usable.is_empty() {
        (Vec::new(), JudgeDiversity::None)
    } else if usable.len() == 1 {
        let only = usable[0];
        let a = format!("{}-a", only.harness);
        if only.model_tiers.unwrap_or(1) >= 2 {
            let b = format!("{}-b", only.harness);
            warnings.push(notice(MessageKey::OnboardWarnSameVendorJudge, &[]));
            (
                vec![
                    route("plan", vec![a.clone()]),
                    route("build", vec![b.clone(), a.clone()]),
                    route("test", vec![b, a.clone()]),
                    route("verify", vec![a]),
                ],
                JudgeDiversity::SameVendorDiffModel,
            )
        } else {
            warnings.push(notice(MessageKey::OnboardWarnSingleJudge, &[]));
            (
                vec![
                    route("plan", vec![a.clone()]),
                    route("build", vec![a.clone()]),
                    route("test", vec![a.clone()]),
                    route("verify", vec![a]),
                ],
                JudgeDiversity::SingleModel,
            )
        }
    } else {
        let high_ids: Vec<String> = usable.iter().map(|c| format!("{}-a", c.harness)).collect();
        let build_ids: Vec<String> = usable
            .iter()
            .map(|c| {
                if c.model_tiers.unwrap_or(1) >= 2 {
                    format!("{}-b", c.harness)
                } else {
                    format!("{}-a", c.harness)
                }
            })
            .collect();
        let mut test_ids = build_ids.clone();
        test_ids.swap(0, 1);
        let mut verify_ids = high_ids.clone();
        verify_ids.swap(0, 1);

        let vendors: BTreeSet<&str> = usable.iter().map(|c| harness_vendor(&c.harness)).collect();
        let diversity = if vendors.len() >= 2 {
            JudgeDiversity::CrossVendor
        } else if usable.iter().any(|c| c.model_tiers.unwrap_or(1) >= 2) {
            warnings.push(notice(MessageKey::OnboardWarnSameVendorJudge, &[]));
            JudgeDiversity::SameVendorDiffModel
        } else {
            warnings.push(notice(MessageKey::OnboardWarnSingleJudge, &[]));
            JudgeDiversity::SingleModel
        };
        (
            vec![
                route("plan", high_ids),
                route("build", build_ids),
                route("test", test_ids),
                route("verify", verify_ids),
            ],
            diversity,
        )
    };

    for cli in &usable {
        if !cli.tested
            && let Some(min_version) = tested_version_specs
                .get(&cli.harness)
                .and_then(|spec| min_version_from_spec(spec))
        {
            warnings.push(notice(
                MessageKey::OnboardWarnVersionUntested,
                &[
                    ("harness", Scalar::Str(cli.harness.clone())),
                    ("min_version", Scalar::Str(min_version)),
                ],
            ));
        }
    }

    OnboardProposal {
        routes,
        judge_diversity,
        run_mode: RunMode::Foreground,
        approval: ApprovalMode::ReviewImportant,
        human_reserve_pct: DEFAULT_HUMAN_RESERVE_PCT,
        allow_api_fallback: false,
        locale,
        warnings,
    }
}

/// Build a complete [`DetectReport`] from [`DetectInputs`].
#[must_use]
pub fn build_detect_report(inputs: DetectInputs) -> DetectReport {
    let proposal = propose_onboarding(&inputs.clis, inputs.locale, &inputs.tested_version_specs);
    let doctor_findings = doctor::findings(
        &inputs.clis,
        &inputs.docker,
        inputs.git_ok,
        &inputs.loose_secret_accounts,
    );
    let mut blockers = doctor::blockers(&doctor_findings);
    if inputs.agent_terminal {
        blockers.push(Blocker {
            code: "agent_terminal".to_owned(),
            message: notice(MessageKey::OnboardCheckAgentTerminal, &[]),
            fix: notice(MessageKey::OnboardFixAgentTerminal, &[]),
        });
    }
    DetectReport {
        at: inputs.at,
        clis: inputs.clis,
        docker: inputs.docker,
        git_ok: inputs.git_ok,
        python_ok: inputs.python_ok,
        platform: inputs.platform,
        terminal: inputs.terminal,
        folder: inputs.folder,
        proposal,
        blockers,
    }
}

/// Validate that `report` satisfies every contract invariant enforced by `orch-tui`
/// (`link::inspect::EngineLink::detect`).
#[must_use]
pub fn valid_detect_report(report: &DetectReport) -> bool {
    let valid_harness = |h: &str| !h.trim().is_empty() && !h.chars().any(char::is_control);
    let valid_cli =
        |cli: &CliDetect| valid_harness(&cli.harness) && cli.model_tiers.is_none_or(|n| n >= 0);
    let valid_notice = |message: &MessageRef| {
        message.text_args.is_empty()
            && message
                .args
                .keys()
                .map(String::as_str)
                .eq(message.key.args().iter().copied())
    };
    let valid_messages = report
        .terminal
        .select_bypass
        .as_str()
        .starts_with("onboard.select_bypass.")
        && report.proposal.warnings.iter().all(|warning| {
            warning.key.as_str().starts_with("onboard.warn.") && valid_notice(warning)
        })
        && report.blockers.iter().all(|blocker| {
            let code = Some(blocker.code.as_str());
            blocker.message.key.as_str().strip_prefix("onboard.check.") == code
                && blocker.fix.key.as_str().strip_prefix("onboard.fix.") == code
                && valid_notice(&blocker.message)
                && valid_notice(&blocker.fix)
                && blocker.message.args == blocker.fix.args
        });
    report.at.is_finite()
        && report.clis.iter().all(valid_cli)
        && valid_messages
        && report.folder.dirty_files.is_none_or(|n| n >= 0)
        && report
            .docker
            .memory_gib
            .is_none_or(|n| n.is_finite() && n >= 0.0)
        && (0..=100).contains(&report.proposal.human_reserve_pct)
}

fn is_usable_cli(cli: &CliDetect) -> bool {
    cli.adapter == "available"
        && match cli.login {
            LoginState::Ok | LoginState::NotNeeded => cli.credential != "missing",
            LoginState::Unknown => matches!(cli.credential.as_str(), "ok" | "expiring"),
            _ => false,
        }
}

fn harness_vendor(harness: &str) -> &str {
    match harness {
        "claude" => "anthropic",
        "codex" => "openai",
        "agy" | "gemini" => "google",
        other => other,
    }
}

fn route(role: &str, offering_ids: Vec<String>) -> RouteProposal {
    RouteProposal {
        role: role.to_owned(),
        offering_ids,
    }
}

fn notice(key: MessageKey, args: &[(&str, Scalar)]) -> MessageRef {
    MessageRef {
        key,
        args: args
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect::<BTreeMap<_, _>>(),
        text_args: BTreeMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    fn assert_matches_scenario(raw: &str) {
        let doc: Value = serde_json::from_str(raw).unwrap();
        let expected: DetectReport =
            serde_json::from_value(doc["queries"]["detect"].clone()).unwrap();
        let built = build_detect_report(DetectInputs {
            at: expected.at,
            clis: expected.clis.clone(),
            docker: expected.docker.clone(),
            git_ok: expected.git_ok,
            python_ok: expected.python_ok,
            platform: expected.platform.clone(),
            terminal: expected.terminal.clone(),
            folder: expected.folder.clone(),
            locale: expected.proposal.locale,
            loose_secret_accounts: Vec::new(),
            agent_terminal: false,
            tested_version_specs: BTreeMap::new(),
        });
        assert!(valid_detect_report(&built));
        assert_eq!(built, expected);
    }

    #[test]
    fn matches_all_three_onboarding_mock_scenarios_exactly() {
        assert_matches_scenario(include_str!(
            "../../../orch-mock/scenarios/onboard_two_clis.json"
        ));
        assert_matches_scenario(include_str!(
            "../../../orch-mock/scenarios/onboard_single_claude.json"
        ));
        assert_matches_scenario(include_str!(
            "../../../orch-mock/scenarios/onboard_no_cli.json"
        ));
    }

    #[test]
    fn detect_terminal_classifies_known_programs_and_fallback() {
        let iterm = detect_terminal(Some("iTerm.app"), None, "macos");
        assert_eq!(iterm.select_bypass, MessageKey::OnboardSelectBypassIterm2);
        assert!(iterm.truecolor);
        assert_eq!(iterm.clipboard, "native");

        let apple = detect_terminal(Some("Apple_Terminal"), None, "macos");
        assert_eq!(
            apple.select_bypass,
            MessageKey::OnboardSelectBypassTerminalApp
        );
        assert!(!apple.truecolor);

        let unknown = detect_terminal(None, Some("truecolor"), "linux");
        assert_eq!(
            unknown.select_bypass,
            MessageKey::OnboardSelectBypassUnknown
        );
        assert!(unknown.truecolor);
        assert_eq!(unknown.clipboard, "osc52");
    }

    #[test]
    fn untested_cli_warning_uses_policy_min_version_across_different_installed_versions() {
        let doc: Value = serde_json::from_str(include_str!(
            "../../../orch-mock/scenarios/onboard_two_clis.json"
        ))
        .unwrap();
        let base: DetectReport = serde_json::from_value(doc["queries"]["detect"].clone()).unwrap();
        let specs = BTreeMap::from([
            ("claude".to_owned(), ">=2.1.336,<=2.1.337".to_owned()),
            ("agy".to_owned(), ">=1.5.24,<=1.5.25".to_owned()),
            ("codex".to_owned(), "==0.175.0".to_owned()),
        ]);

        assert_eq!(
            min_version_from_spec(">=2.1.336,<=2.1.337").as_deref(),
            Some("2.1.336")
        );
        assert_eq!(
            min_version_from_spec("==0.175.0").as_deref(),
            Some("0.175.0")
        );
        assert_eq!(min_version_from_spec("<2.0.0"), None);

        for installed in ["2.1.0", "2.9.9"] {
            let mut clis = base.clis.clone();
            clis[0].tested = false;
            clis[0].version = Some(installed.to_owned());
            let built = build_detect_report(DetectInputs {
                at: base.at,
                clis,
                docker: base.docker.clone(),
                git_ok: true,
                python_ok: true,
                platform: base.platform.clone(),
                terminal: base.terminal.clone(),
                folder: base.folder.clone(),
                locale: Locale::Ko,
                loose_secret_accounts: Vec::new(),
                agent_terminal: true,
                tested_version_specs: specs.clone(),
            });
            assert!(valid_detect_report(&built));
            assert!(built.blockers.iter().any(|b| b.code == "agent_terminal"));
            let warn = built
                .proposal
                .warnings
                .iter()
                .find(|w| w.key == MessageKey::OnboardWarnVersionUntested)
                .expect("expected version_untested warning");
            assert_eq!(
                warn.args.get("harness"),
                Some(&Scalar::Str("claude".to_owned()))
            );
            assert_eq!(
                warn.args.get("min_version"),
                Some(&Scalar::Str("2.1.336".to_owned()))
            );
        }

        // Without a known policy floor, never claim the installed version is min_version.
        let mut clis = base.clis;
        clis[0].tested = false;
        clis[0].version = Some("2.1.0".to_owned());
        let without_policy = build_detect_report(DetectInputs {
            at: base.at,
            clis,
            docker: base.docker,
            git_ok: true,
            python_ok: true,
            platform: base.platform,
            terminal: base.terminal,
            folder: base.folder,
            locale: Locale::Ko,
            loose_secret_accounts: Vec::new(),
            agent_terminal: false,
            tested_version_specs: BTreeMap::new(),
        });
        assert!(valid_detect_report(&without_policy));
        assert!(
            !without_policy
                .proposal
                .warnings
                .iter()
                .any(|w| w.key == MessageKey::OnboardWarnVersionUntested)
        );
    }
}
