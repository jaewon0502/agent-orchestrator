//! The `Snapshot` a screen reads (DESIGN.md §27.3, §27.4), built from the database (S5b 2-alpha
//! α08, PORTING.md S2a and O4). There is no Python reference for the snapshot itself: v4
//! `human/render.py` `load_top_view` is the database read it starts from, and the field rules
//! are DESIGN.md's and the Mock scenarios' (`crates/orch-mock/tests/scenarios.rs`).
//!
//! This first version reads schema 1 to 3. The fields those schemas have no data for are the
//! contract's safe defaults: no limits, places, phase 0 sessions, banners or briefings, no
//! milestones and the `feature` playbook. Later 2-alpha items fill them from schema 4 (α14, α15)
//! and keep the projection in memory (α08b). What the screens get besides (the models at work,
//! the orchestration view, why a card waits) is added by [`explained`].

pub(crate) mod autocomplete;
pub mod briefing;
pub(crate) mod card_spec;
pub mod diagnosis;
mod diff;
pub mod doctor;
pub(crate) mod event_log;
mod feed;
mod orchestration;
pub mod peek;
pub mod settings;
mod signals;
mod snapshot;
mod stage;
mod todo;
mod underway;

pub use feed::{Catchup, Feed, HEARTBEAT_S, RING};
pub(crate) use settings::message;
pub use snapshot::{RECENT_MERGED, SnapshotError, explained, snapshot};
pub(crate) use stage::reviewing;
pub use todo::TodoVersions;
pub use underway::{Count, ProofRun, Review, Underway};
pub(crate) use underway::{Shared, StepRun, Turn};

use std::collections::BTreeSet;

use orch_contract::{
    ApprovalMode, DisplayText, EngineState, JudgeDiversity, LeaseState, Locale, Modes, PlaceRow,
    RoleRouteView, RunMode, TextOrigin, Violation,
};

use crate::policy::schema::{LocaleSetting, Policy};
use crate::policy::snapshot::ApplyPlan;
use crate::quota::AccountSpec;

/// The verify-share target until settings are read (`[quality] verify_share_target`, §32.2).
pub const DEFAULT_VERIFY_SHARE_TARGET: f64 = 0.7;

/// The share of the tokens spent on checking, by the roles of the ledger (§12, §32.1). None
/// before either side has used any.
fn verify_share_actual<'a>(
    by_role: impl IntoIterator<Item = (Option<&'a str>, i64)>,
) -> Option<f64> {
    let (mut verify, mut write) = (0i64, 0i64);
    for (role, tokens) in by_role {
        let side = match role {
            Some("verify" | "proof" | "sweep" | "premise" | "arena") => &mut verify,
            Some("build" | "test" | "chore" | "plan") => &mut write,
            _ => continue,
        };
        *side = side.saturating_add(tokens.max(0));
    }
    let total = verify.saturating_add(write);
    #[allow(clippy::cast_precision_loss)]
    (total > 0).then(|| verify as f64 / total as f64)
}

/// What only the running manager knows, and the settings the snapshot shows until the control
/// files are read (α30).
#[derive(Clone, Debug, PartialEq)]
pub struct EngineFacts {
    /// New at every manager start (§27.3 `EngineHealth.run_id`).
    pub run_id: String,
    /// The last event this snapshot reflects (§27.3 `Snapshot.seq`).
    pub seq: i64,
    /// `Starting`, `Running` or `Degraded`. A stop or a pause makes `Running` read `Paused`.
    pub state: EngineState,
    pub started_at: Option<f64>,
    pub heartbeat_age_s: Option<f64>,
    pub lease: LeaseState,
    pub modes: Modes,
    pub engine_version: String,
    pub verify_share_target: f64,
    /// Control files that differ from the applied snapshot and could be applied: the
    /// `control_apply` row (§27.4), or files that differ and are refused. `None` when they match.
    pub pending_apply: Option<PendingApply>,
    /// The applied routes of each role in their order (§4.3), which `Snapshot.orchestration`
    /// shows with their models. Empty before anything is applied.
    pub roles: Vec<RoleRouteView>,
    /// No settings were applied yet, so no work can run: the `credential_missing` row (§23.1).
    pub no_route: bool,
    /// Configured quota accounts projected into `Snapshot.limits` from schema 4
    /// `quota_observations` (DESIGN.md §27.3, U44).
    pub quota_accounts: Vec<AccountSpec>,
    /// The goals an earlier manager left under way, which this one went on with: the
    /// `"restart"` banner (§26.6, U34).
    pub restarted_goals: BTreeSet<String>,
    /// The machines workers run on, as they were last measured (§18).
    pub places: Vec<PlaceRow>,
    /// What the manager works on beside its own thread.
    pub underway: Underway,
    /// The repository the manager works on.
    pub repo: Option<String>,
}

/// A plan of the control folder that differs from what was applied (§27.4 `control_apply`).
/// The row shows its changes and carries its hash, from this one plan.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingApply {
    /// The plan's hash, which `control_apply{plan_hash}` names ([`ApplyPlan::hash`]).
    pub plan_hash: String,
    /// The plan's changes from the applied snapshot as a person reviews them
    /// ([`ApplyPlan::review_text`]): every changed file, so not empty.
    pub diff: String,
    /// When the manager first found the files differing from what was applied.
    pub since: f64,
    /// What refuses the files as they are now. Then there is no plan: `plan_hash` and `diff`
    /// are empty, and the row only says what to mend.
    pub refused: Vec<Violation>,
}

impl EngineFacts {
    /// A running manager of this build with the default settings (§32.2).
    #[must_use]
    pub fn new(run_id: impl Into<String>, started_at: f64) -> Self {
        Self {
            run_id: run_id.into(),
            seq: 0,
            state: EngineState::Running,
            started_at: Some(started_at),
            heartbeat_age_s: None,
            lease: LeaseState::NotUsed,
            modes: default_modes(),
            engine_version: env!("CARGO_PKG_VERSION").to_owned(),
            verify_share_target: DEFAULT_VERIFY_SHARE_TARGET,
            pending_apply: None,
            roles: Vec::new(),
            no_route: false,
            quota_accounts: Vec::new(),
            restarted_goals: BTreeSet::new(),
            places: Vec::new(),
            underway: Underway::default(),
            repo: None,
        }
    }

    /// Configure the quota accounts projected into `Snapshot.limits`.
    #[must_use]
    pub fn with_quota_accounts(mut self, accounts: Vec<AccountSpec>) -> Self {
        self.quota_accounts = accounts;
        self
    }

    /// The control folder's plan as the manager read it at `now`: a plan that changes
    /// something is waiting to be applied, and keeps the time it was first found while
    /// the files go on changing. No plan (the files cannot be applied) or one that
    /// changes nothing leaves nothing waiting.
    pub fn note_plan(&mut self, plan: Option<&ApplyPlan>, now: f64) {
        let since = self.pending_apply.as_ref().map_or(now, |p| p.since);
        self.pending_apply = plan.filter(|p| p.changed).map(|p| PendingApply {
            plan_hash: p.hash.clone(),
            diff: p.review_text.clone(),
            since,
            refused: Vec::new(),
        });
    }

    /// The control folder as the manager read it at `now` cannot be applied: `refused` says why.
    pub fn note_refusal(&mut self, refused: &[Violation], now: f64) {
        let since = self.pending_apply.as_ref().map_or(now, |p| p.since);
        self.pending_apply = Some(PendingApply {
            plan_hash: String::new(),
            diff: String::new(),
            since,
            refused: refused.to_vec(),
        });
    }

    /// The settings of an applied `policy.toml` in place of the defaults (§32.2): the run
    /// mode, the approval default, the reserve, the verify-share target and the language.
    /// `lang` is the system's `LANG`, which `[ui] locale = "auto"` follows.
    #[must_use]
    pub fn with_policy(mut self, policy: &Policy, lang: Option<&str>) -> Self {
        self.modes.run_mode = policy.run.mode;
        self.modes.approval_default = policy.approval.default;
        self.modes.human_reserve_pct = policy.quota.human_reserve_pct;
        self.modes.locale = locale_of(policy.ui.locale, lang);
        self.verify_share_target = policy.quality.verify_share_target;
        self
    }

    /// The language the default `[ui] locale = "auto"` gives for the system's `LANG`
    /// (§32.2), the other settings kept: what a screen shows before any `policy.toml` is
    /// applied.
    #[must_use]
    pub fn with_language(mut self, lang: Option<&str>) -> Self {
        self.modes.locale = locale_of(Policy::default().ui.locale, lang);
        self
    }
}

/// `[ui] locale` as a screen shows it: `auto` is the system's language (§32.2, U3).
pub(crate) fn locale_of(setting: LocaleSetting, lang: Option<&str>) -> Locale {
    match setting {
        LocaleSetting::Ko => Locale::Ko,
        LocaleSetting::En => Locale::En,
        LocaleSetting::Auto => Locale::of_system(lang),
    }
}

/// The settings' defaults (§32.2, §26.1): foreground, `review_important`, Korean, tier 1 and a
/// 20% reserve. The judge diversity stays unknown until routes are read.
#[must_use]
pub fn default_modes() -> Modes {
    Modes {
        run_mode: RunMode::Foreground,
        judge_diversity: JudgeDiversity::None,
        approval_default: ApprovalMode::ReviewImportant,
        locale: Locale::Ko,
        onboarding_tier: 1,
        human_reserve_pct: 20,
    }
}

/// §27.1: a `DisplayText` keeps at most 2,000 characters.
const TEXT_MAX: usize = 2_000;

/// Text for a screen, cut to [`TEXT_MAX`] characters with `truncated` set when it was longer.
fn shown(text: &str, origin: TextOrigin) -> DisplayText {
    let mut chars = text.char_indices();
    match chars.nth(TEXT_MAX) {
        None => DisplayText::new(text, origin),
        Some((end, _)) => {
            let mut d = DisplayText::new(&text[..end], origin);
            d.truncated = true;
            d
        }
    }
}

/// Cut a text that is on its way to a screen as [`shown`] does.
fn cut(text: &mut DisplayText) {
    if let Some((end, _)) = text.text.char_indices().nth(TEXT_MAX) {
        text.text.truncate(end);
        text.truncated = true;
    }
}

/// `at` on the person's clock, with its day when that is not the one of `now`.
fn local_time(at: f64, now: f64) -> String {
    #[allow(clippy::cast_possible_truncation)]
    let t = at.floor() as libc::time_t;
    // SAFETY: `tm` is a plain C struct that `localtime_r` fills; an all-zero one is valid.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are to live locals; `localtime_r` keeps neither.
    unsafe { libc::localtime_r(&raw const t, &raw mut tm) };
    let clock = format!("{:02}:{:02}", tm.tm_hour, tm.tm_min);
    if day_start(at) == day_start(now) {
        clock
    } else {
        format!("{:02}-{:02} {clock}", tm.tm_mon + 1, tm.tm_mday)
    }
}

/// The local midnight that starts the day `now` falls in (`Counters.merged_today`). When the
/// local time cannot be read, the UTC day.
pub(crate) fn day_start(now: f64) -> f64 {
    #[allow(clippy::cast_possible_truncation)]
    let t = now.floor() as libc::time_t;
    // SAFETY: `tm` is a plain C struct that `localtime_r` fills; an all-zero one is valid.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are to live locals; `localtime_r` keeps neither.
    if unsafe { libc::localtime_r(&raw const t, &raw mut tm) }.is_null() {
        return now - now.rem_euclid(86_400.0);
    }
    tm.tm_hour = 0;
    tm.tm_min = 0;
    tm.tm_sec = 0;
    tm.tm_isdst = -1;
    // SAFETY: as above; `mktime` reads and normalizes the struct it is given.
    let start = unsafe { libc::mktime(&raw mut tm) };
    if start == -1 {
        return now - now.rem_euclid(86_400.0);
    }
    #[allow(clippy::cast_precision_loss)]
    let start = start as f64;
    start
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_follows_the_system_language_and_a_set_one_does_not() {
        for (lang, want) in [
            (Some("ko_KR.UTF-8"), Locale::Ko),
            (Some("ko"), Locale::Ko),
            (Some("KO-kr"), Locale::Ko),
            (Some("ko@euro"), Locale::Ko),
            (Some("kok_IN"), Locale::En),
            (Some("en_US.UTF-8"), Locale::En),
            (Some("C"), Locale::En),
            (Some(""), Locale::En),
            (None, Locale::En),
        ] {
            assert_eq!(locale_of(LocaleSetting::Auto, lang), want, "{lang:?}");
        }
        assert_eq!(locale_of(LocaleSetting::En, Some("ko_KR")), Locale::En);
        assert_eq!(locale_of(LocaleSetting::Ko, None), Locale::Ko);
    }

    #[test]
    fn an_applied_policy_replaces_the_default_settings() {
        let start = EngineFacts::new("run-1", 1.0);
        assert_eq!(
            start
                .clone()
                .with_policy(&Policy::default(), Some("ko_KR.UTF-8")),
            EngineFacts {
                modes: Modes {
                    human_reserve_pct: 0,
                    ..default_modes()
                },
                ..start.clone()
            }
        );
        let mut policy = Policy::default();
        policy.run.mode = RunMode::Unattended;
        policy.approval.default = ApprovalMode::Auto;
        policy.quota.human_reserve_pct = 30;
        policy.quality.verify_share_target = 0.5;
        let f = start.clone().with_policy(&policy, None);
        assert_eq!(
            f.modes,
            Modes {
                run_mode: RunMode::Unattended,
                approval_default: ApprovalMode::Auto,
                human_reserve_pct: 30,
                locale: Locale::En,
                ..default_modes()
            }
        );
        assert_eq!(f.verify_share_target, 0.5);
        assert_eq!(
            (f.run_id, f.seq, f.lease),
            (start.run_id, 0, LeaseState::NotUsed)
        );
    }

    /// The `policy.toml` texts of the reserve's cases (§32.2): the key left out, an explicit
    /// 0, a person's 25, the template a new control folder gets, and a file with 0 that
    /// `orch init` ran over again. Each with the reserve it holds.
    pub(crate) fn reserve_cases() -> Vec<(String, i64)> {
        use crate::policy::init::{template_text, write_templates};
        use crate::policy::schema::POLICY;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("rubrics")).unwrap();
        let zero = "[quota]\nhuman_reserve_pct = 0\n";
        std::fs::write(dir.path().join(POLICY), zero).unwrap();
        let written = write_templates(dir.path()).unwrap();
        assert!(written.kept.contains(&dir.path().join(POLICY)));
        let again = std::fs::read_to_string(dir.path().join(POLICY)).unwrap();
        vec![
            (String::new(), 0),
            (zero.to_owned(), 0),
            ("[quota]\nhuman_reserve_pct = 25\n".to_owned(), 25),
            (template_text(POLICY).unwrap().to_owned(), 20),
            (again, 0),
        ]
    }

    /// A `policy.toml` read without a problem.
    pub(crate) fn read_policy(text: &str) -> Policy {
        use crate::policy::schema::{POLICY, parse_policy, read_toml};
        let mut problems = Vec::new();
        let doc = read_toml(POLICY, text, &mut problems).unwrap();
        let policy = parse_policy(&doc, &mut problems);
        assert_eq!(problems, vec![], "{text}");
        policy
    }

    #[test]
    fn the_modes_and_the_settings_row_show_the_reserve_the_file_holds() {
        use orch_contract::{Scalar, SettingKey};
        for (text, want) in reserve_cases() {
            let policy = read_policy(&text);
            let facts = EngineFacts::new("run-1", 1.0).with_policy(&policy, None);
            assert_eq!(facts.modes.human_reserve_pct, want, "{text}");
            let rows = settings::setting_rows(&settings::SettingsInputs {
                policy: &policy,
                roles: &[],
                vendors: &[],
            });
            let row = rows
                .iter()
                .find(|r| r.key == SettingKey::HumanReservePct)
                .unwrap();
            assert_eq!(row.value, Scalar::Int(want), "{text}");
            let kept: Vec<_> = row
                .options
                .iter()
                .filter(|o| o.value == row.value)
                .collect();
            assert_eq!(kept.len(), 1, "{text}");
            assert_eq!(kept[0].security, "neutral", "{text}");
        }
    }

    #[test]
    fn a_long_text_is_cut_to_its_limit_and_says_so() {
        let short = shown("abc", TextOrigin::Human);
        assert_eq!((short.text(), short.truncated()), ("abc", false));
        let exact = "가".repeat(TEXT_MAX);
        assert!(!shown(&exact, TextOrigin::Human).truncated());
        let long = shown(&"가".repeat(TEXT_MAX + 1), TextOrigin::Model);
        assert_eq!(long.text().chars().count(), TEXT_MAX);
        assert!(long.truncated() && long.tainted());
    }

    #[test]
    fn the_day_starts_at_most_a_day_before_now() {
        for now in [
            1_765_399_400.0,
            1_765_399_400.5,
            1_700_000_000.0,
            86_400.0 * 20_000.0,
        ] {
            let start = day_start(now);
            assert!(
                start <= now && now - start < 25.0 * 3_600.0,
                "{now} {start}"
            );
            assert_eq!(start, start.floor());
            assert_eq!(day_start(start), start, "{now}");
        }
    }
}
