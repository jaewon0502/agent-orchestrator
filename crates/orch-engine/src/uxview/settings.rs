//! The settings screen's rows (DESIGN.md §23.3, §27.10 `SettingRow`, §32.2): one row per
//! [`SettingKey`], in the order of the §23.3 table (items 1 to 9) and the worker count (§7.4)
//! last, each with the value in force, the values it offers and what choosing each one does to the setting's strength.
//!
//! The engine determines the grade (DESIGN.md §23.3): `weaken` asks for the
//! human-only modal, `strengthen` and `neutral` for the plain one. A choice weakens when it lies
//! further than the value in force along its key's weakening order: a higher API cap, API use
//! `always`, approval `auto`, a smaller reserve, the API fallback on, landing on `main`, lighter
//! Seed guardrails; the other way it strengthens. Any change of the run mode needs the
//! human-only modal both ways (§23.3 item 4), so its other value is `weaken` as well. The
//! choices of every other key are neutral (§32.2 for the quality keys, U17 and §23.3 item 2 for
//! the save order and the pins).
//!
//! The values offered are each key's fixed steps and, for a number, the value in force when it
//! is not one of them, so that keeping the value is always a choice. Their order is fixed: a
//! row's choices do not move when its value changes. The Mock's `settings_default` scenario is
//! these rows for the `policy.toml` a new control folder gets, the §32.2 defaults with a 20%
//! reserve (`tests/settings_rows.rs`).
//!
//! `quota.save_order` offers the vendors with a subscription route connected
//! ([`subscription_vendors`]), each once by its `value.vendor.<vendor>` label, in the order of
//! the route table (`anthropic`, `google`, `openai`). A vendor with only an API key has no
//! subscription route, so it is not offered (§27).
//!
//! [`change`] grades a `settings_set` with the same rows, so the modal a request meets is the
//! grade its row showed. A `settings_set` takes one of its row's choices: another value, or a
//! list or map key, is refused (`bad_request`, §27.5), and the confirm gate counts it as
//! weakening ([`setting_change`]).
//!
//! [`refusal`] turns a settings request down before any modal, as the Mock's answers do
//! (`tests/settings_actions.rs`); [`op_label`] is the modal's line.
//!
//! [`settings_view`] is the `settings` query's answer: these rows, the CLIs the last detection
//! found and the promotion steps.

use std::collections::{BTreeMap, BTreeSet};

use orch_contract::{
    ActionParams, ActionRequest, CliDetect, JudgeDiversity, MessageKey, MessageRef, PromoteStep,
    PromoteStepState, RoleRouteView, Scalar, SettingChange, SettingKey, SettingOption, SettingRow,
    SettingShape, SettingsView, StepStatus,
};

use crate::policy::routes::ROUTE_TABLE;
use crate::policy::schema::Policy;
use crate::router::Offering;

/// The API daily caps offered, in dollars (§23.3 item 1, U11).
pub const API_CAP_STEPS: [f64; 3] = [2.0, 5.0, 10.0];
/// The reserves offered, in percent (§23.3 item 5).
pub const RESERVE_STEPS: [i64; 5] = [0, 10, 20, 30, 50];
/// The verify-share targets offered (§23.3 item 9, §26.12).
pub const VERIFY_SHARE_STEPS: [f64; 4] = [0.5, 0.6, 0.7, 0.8];
/// The worker counts offered beside `auto` (§7.4).
pub const MAX_WORKERS_STEPS: [i64; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

/// What the rows need besides the applied `policy.toml`.
#[derive(Clone, Copy, Debug)]
pub struct SettingsInputs<'a> {
    pub policy: &'a Policy,
    /// Each role's routes in the snapshot's order (`Snapshot.orchestration.roles`): the
    /// `parser.pins` choices.
    pub roles: &'a [RoleRouteView],
    /// The vendors with a subscription route connected: the `quota.save_order` choices.
    pub vendors: &'a [String],
}

const NEUTRAL: &str = "neutral";
const WEAKEN: &str = "weaken";
const STRENGTHEN: &str = "strengthen";

/// `weaken` past `current` on the weakening order, `strengthen` before it.
fn grade<T: PartialOrd>(choice: T, current: T) -> &'static str {
    if choice > current {
        WEAKEN
    } else if choice < current {
        STRENGTHEN
    } else {
        NEUTRAL
    }
}

pub(super) fn message(key: MessageKey, args: &[(&str, Scalar)]) -> MessageRef {
    MessageRef {
        key,
        args: args
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
        text_args: BTreeMap::new(),
    }
}

fn choice(value: Scalar, label: MessageRef, security: &str) -> SettingOption {
    SettingOption {
        value,
        label,
        security: security.to_owned(),
        entry: None,
    }
}

fn row(key: SettingKey, value: Scalar, options: Vec<SettingOption>) -> SettingRow {
    SettingRow {
        key,
        scope: None,
        value,
        options,
        disabled_reason: None,
        list: Vec::new(),
        map: BTreeMap::new(),
    }
}

/// A row of named values; `rank` is each value's place on the weakening order. With
/// `any_change_weakens`, every value but the one in force is `weaken`.
fn named(
    key: SettingKey,
    current: &str,
    values: &[(&str, MessageKey, u8)],
    any_change_weakens: bool,
) -> SettingRow {
    let now = values
        .iter()
        .find(|(v, _, _)| *v == current)
        .map_or(0, |(_, _, rank)| *rank);
    let options = values
        .iter()
        .map(|&(v, label, rank)| {
            let security = if any_change_weakens {
                if v == current { NEUTRAL } else { WEAKEN }
            } else {
                grade(rank, now)
            };
            choice(Scalar::Str(v.to_owned()), message(label, &[]), security)
        })
        .collect();
    row(key, Scalar::Str(current.to_owned()), options)
}

/// An on/off row: the default first, then the other value. `on_weakens` puts on past off.
fn toggle(key: SettingKey, current: bool, default: bool, on_weakens: bool) -> SettingRow {
    let options = [default, !default]
        .into_iter()
        .map(|v| {
            let label = if v {
                MessageKey::ValueOn
            } else {
                MessageKey::ValueOff
            };
            let security = if on_weakens {
                grade(v, current)
            } else {
                NEUTRAL
            };
            choice(Scalar::Bool(v), message(label, &[]), security)
        })
        .collect();
    row(key, Scalar::Bool(current), options)
}

/// The steps with `current` among them, rising.
fn with_current<T: PartialOrd + Copy>(steps: &[T], current: T) -> Vec<T> {
    let mut all = steps.to_vec();
    if !all.contains(&current) {
        let at = all.iter().position(|s| *s > current).unwrap_or(all.len());
        all.insert(at, current);
    }
    all
}

/// `value.percent` takes a whole percent when `share * 100` is exact, and otherwise shifts the
/// decimal point by two places so fractional shares stay distinct from nearby whole steps.
fn percent(share: f64) -> Scalar {
    let text = share.abs().to_string();
    let (int, frac) = text.split_once('.').unwrap_or((&text, ""));
    let mut digits = String::with_capacity(int.len() + 2);
    digits.push_str(int);
    let mut frac_chars = frac.chars();
    digits.push(frac_chars.next().unwrap_or('0'));
    digits.push(frac_chars.next().unwrap_or('0'));
    let rest = frac_chars.as_str().trim_end_matches('0');
    let Ok(whole) = digits.parse::<i64>() else {
        return Scalar::Str(share.to_string());
    };
    let sign = if share.is_sign_negative() && share != 0.0 {
        "-"
    } else {
        ""
    };
    if rest.is_empty() {
        Scalar::Int(if sign.is_empty() { whole } else { -whole })
    } else {
        Scalar::Str(format!("{sign}{whole}.{rest}"))
    }
}

fn vendor_label(vendor: &str) -> Option<MessageKey> {
    match vendor {
        "anthropic" => Some(MessageKey::ValueVendorAnthropic),
        "google" => Some(MessageKey::ValueVendorGoogle),
        "openai" => Some(MessageKey::ValueVendorOpenai),
        _ => None,
    }
}

/// The promotion steps (§23.2) before any has run: each `pending`, with no detail. The wizard
/// that runs them comes after 2-alpha (DECISIONS_2026-12-09 §4), so this is every promotion
/// state the engine has until then.
#[must_use]
pub fn promote_pending() -> Vec<PromoteStepState> {
    PromoteStep::ALL
        .into_iter()
        .map(|step| PromoteStepState {
            step,
            status: StepStatus::Pending,
            detail: None,
        })
        .collect()
}

/// The `settings` query's answer (§27.10): [`setting_rows`], `clis` as the last CLI detection
/// found them (§26.1), and `promote`.
#[must_use]
pub fn settings_view(
    inputs: &SettingsInputs<'_>,
    clis: Vec<CliDetect>,
    promote: Vec<PromoteStepState>,
) -> SettingsView {
    SettingsView {
        rows: setting_rows(inputs),
        clis,
        promote,
    }
}

/// The vendors of the subscription routes, once each, in the route table's order.
fn route_vendors() -> Vec<&'static str> {
    let mut vendors = Vec::new();
    for (_, _, owner) in ROUTE_TABLE {
        if let Some(vendor) = owner.strip_suffix(":subscription")
            && !vendors.contains(&vendor)
        {
            vendors.push(vendor);
        }
    }
    vendors
}

/// The vendors a save order can name (§27): those with an offering on a subscription route,
/// once each however many roles use one, in the route table's order. An offering on an API
/// route draws from no subscription, so a vendor with only an API key is not one.
#[must_use]
pub fn subscription_vendors(offerings: &[Offering]) -> Vec<String> {
    route_vendors()
        .into_iter()
        .filter(|v| {
            offerings
                .iter()
                .any(|o| o.limit_owner.strip_suffix(":subscription") == Some(*v))
        })
        .map(String::from)
        .collect()
}
/// The rows of `SettingsView` (§27.10), in the §23.3 order.
#[must_use]
pub fn setting_rows(inputs: &SettingsInputs<'_>) -> Vec<SettingRow> {
    use MessageKey as M;
    use SettingKey as K;
    let p = inputs.policy;
    let d = Policy::default();

    let cap = p.credits.api_daily_cap_usd;
    let cap_row = row(
        K::CreditsApiDailyCapUsd,
        Scalar::Float(cap),
        with_current(&API_CAP_STEPS, cap)
            .into_iter()
            .map(|v| {
                let label = message(M::ValueUsd, &[("usd", Scalar::Str(v.to_string()))]);
                choice(Scalar::Float(v), label, grade(v, cap))
            })
            .collect(),
    );
    let reserve = p.quota.human_reserve_pct;
    let reserve_row = row(
        K::HumanReservePct,
        Scalar::Int(reserve),
        with_current(&RESERVE_STEPS, reserve)
            .into_iter()
            .map(|v| {
                let label = message(M::ValuePercent, &[("value", Scalar::Int(v))]);
                choice(Scalar::Int(v), label, grade(-v, -reserve))
            })
            .collect(),
    );
    let share = p.quality.verify_share_target;
    let share_row = row(
        K::VerifyShareTarget,
        Scalar::Float(share),
        with_current(&VERIFY_SHARE_STEPS, share)
            .into_iter()
            .map(|v| {
                let label = message(M::ValuePercent, &[("value", percent(v))]);
                choice(Scalar::Float(v), label, NEUTRAL)
            })
            .collect(),
    );
    let premise_row = row(
        K::PremiseReviewAfter,
        Scalar::Int(p.quality.premise_review_after),
        [2, 0]
            .into_iter()
            .map(|v| {
                let label = if v == 0 {
                    message(M::ValueOff, &[])
                } else {
                    message(M::ValuePremiseReviewAfter, &[("value", Scalar::Int(v))])
                };
                choice(Scalar::Int(v), label, NEUTRAL)
            })
            .collect(),
    );
    // Any number keeps the memory protection (§7.4), so no choice weakens anything.
    let max_workers = p.memory.max_workers.map(i64::from);
    let auto = || Scalar::Str("auto".to_owned());
    let counts = match max_workers {
        Some(n) => with_current(&MAX_WORKERS_STEPS, n),
        None => MAX_WORKERS_STEPS.to_vec(),
    };
    let max_workers_row = row(
        K::MemoryMaxWorkers,
        max_workers.map_or_else(auto, Scalar::Int),
        std::iter::once(choice(
            auto(),
            message(M::ValueMaxWorkersAuto, &[]),
            NEUTRAL,
        ))
        .chain(counts.into_iter().map(|v| {
            let label = message(M::ValueMaxWorkersUpTo, &[("value", Scalar::Int(v))]);
            choice(Scalar::Int(v), label, NEUTRAL)
        }))
        .collect(),
    );
    let save_order_row = SettingRow {
        list: p.quota.save_order.clone(),
        ..row(
            K::QuotaSaveOrder,
            Scalar::Null,
            route_vendors()
                .into_iter()
                .filter(|v| inputs.vendors.iter().any(|c| c == v))
                .filter_map(|v| {
                    let label = vendor_label(v)?;
                    Some(choice(
                        Scalar::Str(v.to_string()),
                        message(label, &[]),
                        NEUTRAL,
                    ))
                })
                .collect(),
        )
    };
    let pins_row = SettingRow {
        map: p.parser.pins.clone(),
        ..row(
            K::ParserPins,
            Scalar::Null,
            inputs
                .roles
                .iter()
                .flat_map(|r| {
                    let auto = choice(Scalar::Null, message(M::ValuePinAuto, &[]), NEUTRAL);
                    let pins = r.order.iter().map(|id| {
                        let label = message(
                            M::ValueOffering,
                            &[("offering_id", Scalar::Str(id.clone()))],
                        );
                        choice(Scalar::Str(id.clone()), label, NEUTRAL)
                    });
                    std::iter::once(auto).chain(pins).map(|o| SettingOption {
                        entry: Some(r.role.clone()),
                        ..o
                    })
                })
                .collect(),
        )
    };

    vec![
        cap_row,
        named(
            K::CreditsApiUseWhen,
            p.credits.api_use_when.as_str(),
            &[
                ("after_subscription", M::ValueApiUseWhenAfterSubscription, 0),
                ("always", M::ValueApiUseWhenAlways, 1),
            ],
            false,
        ),
        toggle(K::ParserEnabled, p.parser.enabled, d.parser.enabled, false),
        pins_row,
        named(
            K::ApprovalDefault,
            p.approval.default.as_str(),
            &[
                ("review_important", M::ValueApprovalReviewImportant, 0),
                ("auto", M::ValueApprovalAuto, 1),
            ],
            false,
        ),
        named(
            K::RunMode,
            p.run.mode.as_str(),
            &[
                ("foreground", M::ValueRunModeForeground, 0),
                ("unattended", M::ValueRunModeUnattended, 0),
            ],
            true,
        ),
        reserve_row,
        save_order_row,
        toggle(
            K::AllowApiFallback,
            p.credits.allow_api_fallback,
            d.credits.allow_api_fallback,
            true,
        ),
        toggle(
            K::SkillsAutoScan,
            p.skills.auto_scan,
            d.skills.auto_scan,
            false,
        ),
        named(
            K::LandingDefault,
            p.landing.default.as_str(),
            &[
                ("branch", M::ValueLandingBranch, 0),
                ("draft_pr", M::ValueLandingDraftPr, 0),
                ("main", M::ValueLandingMain, 1),
            ],
            false,
        ),
        toggle(K::AlertsDesktop, p.alerts.desktop, d.alerts.desktop, false),
        named(
            K::UiLocale,
            p.ui.locale.as_str(),
            &[
                ("auto", M::ValueLocaleAuto, 0),
                ("ko", M::ValueLocaleKo, 0),
                ("en", M::ValueLocaleEn, 0),
            ],
            false,
        ),
        toggle(K::UiMouse, p.ui.mouse, d.ui.mouse, false),
        named(
            K::SeedGuardrails,
            p.seed.guardrails.as_str(),
            &[
                ("strict", M::ValueGuardrailsStrict, 0),
                ("light", M::ValueGuardrailsLight, 1),
                ("off", M::ValueOff, 2),
            ],
            false,
        ),
        premise_row,
        named(
            K::Arena,
            p.quality.arena.as_str(),
            &[("ask", M::ValueArenaAsk, 0), ("off", M::ValueOff, 0)],
            false,
        ),
        share_row,
        max_workers_row,
    ]
}

/// What setting `key` to `value` does (§23.3, §27.5 `settings_set`): the grade of that choice
/// in the key's row, `weaken` as [`SettingChange::Weakens`] and `strengthen` or `neutral` as
/// [`SettingChange::Neutral`]. `None` when `key` is a list or a map or its row does not offer
/// `value`: the engine refuses that request.
#[must_use]
pub fn change(
    inputs: &SettingsInputs<'_>,
    key: SettingKey,
    value: &Scalar,
) -> Option<SettingChange> {
    let option = offered(inputs, key, value)?;
    Some(if option.security == WEAKEN {
        SettingChange::Weakens
    } else {
        SettingChange::Neutral
    })
}

/// The choice of `key`'s row with `value`: `None` for a key that is not a single value, and for
/// a value its row does not offer.
fn offered(inputs: &SettingsInputs<'_>, key: SettingKey, value: &Scalar) -> Option<SettingOption> {
    if key.shape() != SettingShape::Scalar {
        return None;
    }
    let row = setting_rows(inputs).into_iter().find(|r| r.key == key)?;
    row.options.into_iter().find(|o| o.value == *value)
}

/// [`orch_contract::ConfirmState::setting`] for `params`: a `settings_set`'s [`change`], and
/// [`SettingChange::Weakens`] for one the engine will refuse, so that it never asks for less
/// than the human-only modal. Any other action changes no single value.
#[must_use]
pub fn setting_change(inputs: &SettingsInputs<'_>, params: &ActionParams) -> SettingChange {
    match params {
        ActionParams::SettingsSet { key, value } => {
            change(inputs, *key, value).unwrap_or(SettingChange::Weakens)
        }
        _ => SettingChange::Neutral,
    }
}

/// Why the engine turns a settings request down before any modal (§27.5): the answer is
/// `rejected` with [`Refusal::code`] and [`Refusal::message`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The request does not fit its row: a key of another shape, a value, list or pin the row
    /// does not offer, or a target (`error.bad_request`).
    BadRequest,
    /// A value the row offers that the engine does not take now (`error.refused`): the switch
    /// to unattended, which is the promotion wizard's last step (§23.2), and landing on `main`
    /// with a single judge or none (§23.1, §34 question 2).
    Refused,
}

impl Refusal {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::BadRequest => "bad_request",
            Self::Refused => "refused",
        }
    }

    #[must_use]
    pub const fn message(self) -> MessageKey {
        match self {
            Self::BadRequest => MessageKey::ErrorBadRequest,
            Self::Refused => MessageKey::ErrorRefused,
        }
    }
}

/// What turns `req` down before the confirm gate asks anything (§27.5): `None` for a settings
/// request that may go on, and for any other action. `judge` is the judge diversity the routes
/// give now (`Modes.judge_diversity`).
#[must_use]
pub fn refusal(
    inputs: &SettingsInputs<'_>,
    judge: JudgeDiversity,
    req: &ActionRequest,
) -> Option<Refusal> {
    let row = |key| {
        setting_rows(inputs)
            .into_iter()
            .find(|r: &SettingRow| r.key == key)
    };
    let fits = match &req.params {
        ActionParams::SettingsSet { key, value } => {
            if change(inputs, *key, value).is_none() {
                false
            } else if is(*key, value, SettingKey::RunMode, "unattended")
                || (is(*key, value, SettingKey::LandingDefault, "main")
                    && matches!(judge, JudgeDiversity::SingleModel | JudgeDiversity::None))
            {
                return Some(Refusal::Refused);
            } else {
                true
            }
        }
        ActionParams::SettingsSetList { key, values } => {
            let mut seen = BTreeSet::new();
            key.shape() == SettingShape::List
                && row(*key).is_some_and(|row| {
                    values.iter().all(|v| {
                        seen.insert(v)
                            && row
                                .options
                                .iter()
                                .any(|o| matches!(&o.value, Scalar::Str(s) if s == v))
                    })
                })
        }
        ActionParams::SettingsPin { role, offering_id } => {
            let want = offering_id.clone().map_or(Scalar::Null, Scalar::Str);
            row(SettingKey::ParserPins).is_some_and(|row| {
                row.options
                    .iter()
                    .any(|o| o.entry.as_ref() == Some(role) && o.value == want)
            })
        }
        _ => return None,
    };
    if !fits || req.target.is_some() || req.item_id.is_some() {
        Some(Refusal::BadRequest)
    } else {
        None
    }
}

fn is(key: SettingKey, value: &Scalar, want_key: SettingKey, want: &str) -> bool {
    key == want_key && str_is(value, want)
}

fn str_is(value: &Scalar, want: &str) -> bool {
    matches!(value, Scalar::Str(v) if v == want)
}

/// The settings label `setting.<key>`.
fn setting_label(key: SettingKey) -> MessageKey {
    serde_json::from_value(serde_json::Value::String(format!(
        "setting.{}",
        key.as_str()
    )))
    .expect("every setting key has its setting.<key> label")
}

/// The modal's `op_label` for a settings request (§27.5 `ConfirmChallenge.op_label`): a change
/// that weakens its setting names what it does (`confirm.setting.<key>.<value>`), any other the
/// setting it changes (`setting.<key>`). `None` for any other action.
#[must_use]
pub fn op_label(inputs: &SettingsInputs<'_>, params: &ActionParams) -> Option<MessageRef> {
    use MessageKey as M;
    use SettingKey as K;
    let key = match params {
        ActionParams::SettingsSet { key, value } => {
            let option = offered(inputs, *key, value);
            let weakens = option.as_ref().is_some_and(|o| o.security == WEAKEN);
            let named = |want| str_is(value, want);
            let specific = match key {
                K::ApprovalDefault if named("auto") => Some(M::ConfirmSettingApprovalDefaultAuto),
                K::RunMode if named("foreground") => Some(M::ConfirmSettingRunModeForeground),
                K::HumanReservePct => Some(M::ConfirmSettingQuotaHumanReservePctLower),
                K::AllowApiFallback => Some(M::ConfirmSettingCreditsAllowApiFallbackOn),
                K::CreditsApiUseWhen if named("always") => {
                    Some(M::ConfirmSettingCreditsApiUseWhenAlways)
                }
                K::CreditsApiDailyCapUsd => Some(M::ConfirmSettingCreditsApiDailyCapUsdRaise),
                K::LandingDefault if named("main") => Some(M::ConfirmSettingLandingDefaultMain),
                K::SeedGuardrails if named("light") => Some(M::ConfirmSettingSeedGuardrailsLight),
                K::SeedGuardrails if named("off") => Some(M::ConfirmSettingSeedGuardrailsOff),
                _ => None,
            };
            match (specific, option) {
                // The new value as its choice says it (`value`, `usd`), with only the
                // arguments the line takes.
                (Some(m), Some(choice)) if weakens => {
                    let args: Vec<(&str, Scalar)> = m
                        .args()
                        .iter()
                        .filter_map(|a| choice.label.args.get(*a).map(|v| (*a, v.clone())))
                        .collect();
                    return Some(message(m, &args));
                }
                _ => setting_label(*key),
            }
        }
        ActionParams::SettingsSetList { key, .. } => setting_label(*key),
        ActionParams::SettingsPin { .. } => M::SettingParserPins,
        _ => return None,
    };
    Some(message(key, &[]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_contract::ids::Kind;
    use orch_contract::{
        ApprovalMode, ConfirmNeed, ConfirmState, LandingTarget, RunMode, TargetRef,
    };

    use crate::policy::schema::{ApiUseWhen, ArenaSetting, Guardrails, LocaleSetting};

    fn rows(policy: &Policy, roles: &[RoleRouteView], vendors: &[&str]) -> Vec<SettingRow> {
        let vendors: Vec<String> = vendors.iter().map(|v| (*v).to_string()).collect();
        setting_rows(&SettingsInputs {
            policy,
            roles,
            vendors: &vendors,
        })
    }

    fn of(rows: &[SettingRow], key: SettingKey) -> &SettingRow {
        rows.iter().find(|r| r.key == key).unwrap()
    }

    /// Each choice's value and grade.
    fn grades(row: &SettingRow) -> Vec<(Scalar, &str)> {
        row.options
            .iter()
            .map(|o| (o.value.clone(), o.security.as_str()))
            .collect()
    }

    fn s(t: &str) -> Scalar {
        Scalar::Str(t.into())
    }

    #[test]
    fn a_choice_past_the_value_in_force_weakens_and_one_before_it_strengthens() {
        let mut p = Policy::default();
        p.credits.api_daily_cap_usd = 7.5;
        p.quota.human_reserve_pct = 25;
        p.quality.verify_share_target = 0.57;
        p.approval.default = ApprovalMode::Auto;
        p.run.mode = RunMode::Unattended;
        p.landing.default = LandingTarget::Main;
        p.seed.guardrails = Guardrails::Light;
        p.credits.allow_api_fallback = true;
        p.credits.api_use_when = ApiUseWhen::Always;
        let r = rows(&p, &[], &[]);
        use SettingKey as K;
        assert_eq!(
            grades(of(&r, K::CreditsApiDailyCapUsd)),
            [
                (Scalar::Float(2.0), STRENGTHEN),
                (Scalar::Float(5.0), STRENGTHEN),
                (Scalar::Float(7.5), NEUTRAL),
                (Scalar::Float(10.0), WEAKEN),
            ]
        );
        assert_eq!(
            of(&r, K::CreditsApiDailyCapUsd).options[2].label.args["usd"],
            s("7.5")
        );
        assert_eq!(
            grades(of(&r, K::HumanReservePct)),
            [
                (Scalar::Int(0), WEAKEN),
                (Scalar::Int(10), WEAKEN),
                (Scalar::Int(20), WEAKEN),
                (Scalar::Int(25), NEUTRAL),
                (Scalar::Int(30), STRENGTHEN),
                (Scalar::Int(50), STRENGTHEN),
            ]
        );
        let share = of(&r, K::VerifyShareTarget);
        assert_eq!(share.value, Scalar::Float(0.57));
        let shares: Vec<(Scalar, Scalar)> = share
            .options
            .iter()
            .map(|o| (o.value.clone(), o.label.args["value"].clone()))
            .collect();
        assert_eq!(
            shares,
            [(0.5, 50), (0.57, 57), (0.6, 60), (0.7, 70), (0.8, 80)]
                .map(|(v, pct)| (Scalar::Float(v), Scalar::Int(pct)))
        );
        assert!(share.options.iter().all(|o| o.security == NEUTRAL));
        assert_eq!(
            grades(of(&r, K::ApprovalDefault)),
            [(s("review_important"), STRENGTHEN), (s("auto"), NEUTRAL)]
        );
        // Both ways of the run mode take the human-only modal (§23.3 item 4).
        assert_eq!(
            grades(of(&r, K::RunMode)),
            [(s("foreground"), WEAKEN), (s("unattended"), NEUTRAL)]
        );
        assert_eq!(
            grades(of(&rows(&Policy::default(), &[], &[]), K::RunMode)),
            [(s("foreground"), NEUTRAL), (s("unattended"), WEAKEN)]
        );
        assert_eq!(
            grades(of(&r, K::LandingDefault)),
            [
                (s("branch"), STRENGTHEN),
                (s("draft_pr"), STRENGTHEN),
                (s("main"), NEUTRAL)
            ]
        );
        assert_eq!(
            grades(of(&r, K::SeedGuardrails)),
            [
                (s("strict"), STRENGTHEN),
                (s("light"), NEUTRAL),
                (s("off"), WEAKEN)
            ]
        );
        // A value in force past every step comes last.
        let mut high = Policy::default();
        high.credits.api_daily_cap_usd = 20.0;
        assert_eq!(
            grades(of(&rows(&high, &[], &[]), K::CreditsApiDailyCapUsd)),
            [
                (Scalar::Float(2.0), STRENGTHEN),
                (Scalar::Float(5.0), STRENGTHEN),
                (Scalar::Float(10.0), STRENGTHEN),
                (Scalar::Float(20.0), NEUTRAL),
            ]
        );
        assert_eq!(
            grades(of(&r, K::CreditsApiUseWhen)),
            [
                (s("after_subscription"), STRENGTHEN),
                (s("always"), NEUTRAL)
            ]
        );
        let fallback = of(&r, K::AllowApiFallback);
        assert_eq!(fallback.value, Scalar::Bool(true));
        assert_eq!(
            grades(fallback),
            [
                (Scalar::Bool(false), STRENGTHEN),
                (Scalar::Bool(true), NEUTRAL)
            ]
        );
    }

    #[test]
    fn the_choices_keep_their_order_when_the_value_changes() {
        let mut p = Policy::default();
        p.ui.mouse = false;
        p.alerts.desktop = true;
        p.quality.premise_review_after = 0;
        p.ui.locale = LocaleSetting::Ko;
        p.quality.arena = ArenaSetting::Off;
        let r = rows(&p, &[], &[]);
        assert_eq!(
            grades(of(&r, K::UiLocale)),
            [(s("auto"), NEUTRAL), (s("ko"), NEUTRAL), (s("en"), NEUTRAL)]
        );
        assert_eq!(of(&r, K::UiLocale).value, s("ko"));
        assert_eq!(of(&r, K::Arena).value, s("off"));
        use SettingKey as K;
        assert_eq!(
            grades(of(&r, K::UiMouse)),
            [
                (Scalar::Bool(true), NEUTRAL),
                (Scalar::Bool(false), NEUTRAL)
            ]
        );
        assert_eq!(of(&r, K::UiMouse).value, Scalar::Bool(false));
        assert_eq!(
            grades(of(&r, K::AlertsDesktop)),
            [
                (Scalar::Bool(false), NEUTRAL),
                (Scalar::Bool(true), NEUTRAL)
            ]
        );
        let premise = of(&r, K::PremiseReviewAfter);
        assert_eq!(premise.value, Scalar::Int(0));
        assert_eq!(
            grades(premise),
            [(Scalar::Int(2), NEUTRAL), (Scalar::Int(0), NEUTRAL)]
        );
        assert_eq!(premise.options[1].label.key, MessageKey::ValueOff);
    }

    fn offering(harness: &str, route: &str, vendor: &str, limit_owner: &str) -> Offering {
        Offering {
            id: Offering::make_id(harness, route, "m", Some("high")),
            harness: harness.into(),
            route: route.into(),
            model_alias: "m".into(),
            model: "m".into(),
            effort: Some("high".into()),
            model_vendor: vendor.into(),
            limit_owner: limit_owner.into(),
        }
    }

    #[test]
    fn each_subscription_vendor_is_offered_once_and_an_api_key_alone_is_not() {
        let claude = offering(
            "claude",
            "claude_plan",
            "anthropic",
            "anthropic:subscription",
        );
        let codex = offering("codex", "codex_chatgpt", "openai", "openai:subscription");
        let agy = offering("agy", "google_plan", "google", "google:subscription");
        // Codex serves two roles, listed before the others: once, in the route table's order.
        let served = [codex.clone(), claude.clone(), codex, agy];
        assert_eq!(
            subscription_vendors(&served),
            ["anthropic", "google", "openai"]
        );
        // On the API route Codex draws from no subscription: openai is not offered, though
        // the model is still openai's.
        let api = offering("codex", "openai_api", "openai", "");
        assert_eq!(subscription_vendors(&[claude, api]), ["anthropic"]);
        assert!(subscription_vendors(&[]).is_empty());

        let order = |vendors: &[&str]| {
            let r = rows(&Policy::default(), &[], vendors);
            grades(of(&r, SettingKey::QuotaSaveOrder))
                .into_iter()
                .map(|(v, _)| v)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            order(&["openai", "anthropic", "openai"]),
            [s("anthropic"), s("openai")]
        );
        assert!(order(&["mistral"]).is_empty());
        // Every subscription route's vendor has its label.
        assert!(route_vendors().iter().all(|v| vendor_label(v).is_some()));
    }

    #[test]
    fn the_save_order_and_the_pins_carry_their_value_and_offer_what_is_connected() {
        let mut p = Policy::default();
        p.quota.save_order = vec!["google".into(), "openai".into()];
        p.parser.pins.insert("build".into(), "agy-b".into());
        let route = |role: &str, order: &[&str]| RoleRouteView {
            role: role.into(),
            order: order.iter().map(|o| (*o).to_string()).collect(),
            active: Vec::new(),
            models: Vec::new(),
            skipped: Vec::new(),
            running_attempts: 0,
        };
        let roles = [route("build", &["claude-b", "agy-b"]), route("verify", &[])];
        let r = rows(&p, &roles, &["anthropic", "openai", "google"]);
        let order = of(&r, SettingKey::QuotaSaveOrder);
        assert_eq!((&order.value, order.map.is_empty()), (&Scalar::Null, true));
        assert_eq!(order.list, ["google", "openai"]);
        // In the route table's order, not the given one.
        assert_eq!(
            grades(order),
            [
                (s("anthropic"), NEUTRAL),
                (s("google"), NEUTRAL),
                (s("openai"), NEUTRAL)
            ]
        );
        let pins = of(&r, SettingKey::ParserPins);
        assert_eq!((&pins.value, pins.list.is_empty()), (&Scalar::Null, true));
        assert_eq!(pins.map.get("build").map(String::as_str), Some("agy-b"));
        let offered: Vec<(Option<&str>, Scalar)> = pins
            .options
            .iter()
            .map(|o| (o.entry.as_deref(), o.value.clone()))
            .collect();
        assert_eq!(
            offered,
            [
                (Some("build"), Scalar::Null),
                (Some("build"), s("claude-b")),
                (Some("build"), s("agy-b")),
                (Some("verify"), Scalar::Null),
            ]
        );
        assert!(pins.options.iter().all(|o| o.security == NEUTRAL));
        let others = r
            .iter()
            .filter(|row| row.key != SettingKey::ParserPins)
            .flat_map(|row| &row.options);
        assert!(others.into_iter().all(|o| o.entry.is_none()));
    }

    #[test]
    fn every_key_has_one_row_with_no_reason_to_disable_it() {
        let r = rows(&Policy::default(), &[], &[]);
        let mut keys: Vec<SettingKey> = r.iter().map(|row| row.key).collect();
        keys.sort();
        let mut all = SettingKey::ALL.to_vec();
        all.sort();
        assert_eq!(keys, all);
        assert!(
            r.iter()
                .all(|row| row.scope.is_none() && row.disabled_reason.is_none())
        );
    }

    #[test]
    fn the_worker_count_offers_auto_the_steps_and_the_number_in_force() {
        let mut p = Policy::default();
        let offered = |p: &Policy| {
            let rows = rows(p, &[], &[]);
            let row = of(&rows, SettingKey::MemoryMaxWorkers);
            assert!(row.options.iter().all(|o| o.security == NEUTRAL));
            let values: Vec<Scalar> = row.options.iter().map(|o| o.value.clone()).collect();
            (row.value.clone(), values)
        };
        let steps = std::iter::once(s("auto")).chain((1..=8).map(Scalar::Int));
        let mut all: Vec<Scalar> = steps.collect();
        assert_eq!(offered(&p), (s("auto"), all.clone()));
        p.memory.max_workers = Some(3);
        assert_eq!(offered(&p), (Scalar::Int(3), all.clone()));
        p.memory.max_workers = Some(12);
        all.push(Scalar::Int(12));
        assert_eq!(offered(&p), (Scalar::Int(12), all));
    }

    #[test]
    fn a_change_has_the_grade_its_row_shows() {
        let mut p = Policy::default();
        p.credits.api_daily_cap_usd = 7.5;
        p.quota.human_reserve_pct = 25;
        p.seed.guardrails = Guardrails::Light;
        p.run.mode = RunMode::Unattended;
        let inputs = SettingsInputs {
            policy: &p,
            roles: &[],
            vendors: &[],
        };
        let mut seen = 0;
        for row in rows(&p, &[], &[]) {
            if row.key.shape() != SettingShape::Scalar {
                continue;
            }
            for o in &row.options {
                let want = if o.security == WEAKEN {
                    SettingChange::Weakens
                } else {
                    SettingChange::Neutral
                };
                assert_eq!(
                    change(&inputs, row.key, &o.value),
                    Some(want),
                    "{:?} {:?}",
                    row.key,
                    o.value
                );
                seen += 1;
            }
        }
        // Seventeen single-value rows; the cap and the reserve offer the value in force too.
        assert_eq!(seen, 52);
        use SettingKey as K;
        let f = Scalar::Float;
        assert_eq!(
            change(&inputs, K::CreditsApiDailyCapUsd, &f(10.0)),
            Some(SettingChange::Weakens)
        );
        assert_eq!(
            change(&inputs, K::CreditsApiDailyCapUsd, &f(2.0)),
            Some(SettingChange::Neutral)
        );
        assert_eq!(
            change(&inputs, K::HumanReservePct, &Scalar::Int(0)),
            Some(SettingChange::Weakens)
        );
        assert_eq!(
            change(&inputs, K::SeedGuardrails, &s("off")),
            Some(SettingChange::Weakens)
        );
        assert_eq!(
            change(&inputs, K::SeedGuardrails, &s("strict")),
            Some(SettingChange::Neutral)
        );
        assert_eq!(
            change(&inputs, K::RunMode, &s("foreground")),
            Some(SettingChange::Weakens)
        );
        assert_eq!(
            change(&inputs, K::RunMode, &s("unattended")),
            Some(SettingChange::Neutral)
        );
    }

    #[test]
    fn a_value_the_row_does_not_offer_is_no_change() {
        let p = Policy::default();
        // With a vendor and a route, so that the list and the map rows offer something.
        let roles = [RoleRouteView {
            role: "verify".into(),
            order: vec!["claude-v".into()],
            active: Vec::new(),
            models: Vec::new(),
            skipped: Vec::new(),
            running_attempts: 0,
        }];
        let vendors = ["anthropic".to_string()];
        let inputs = SettingsInputs {
            policy: &p,
            roles: &roles,
            vendors: &vendors,
        };
        use SettingKey as K;
        for (key, value) in [
            // Not a step, and not the value in force.
            (K::CreditsApiDailyCapUsd, Scalar::Float(7.0)),
            // The right number in the wrong type.
            (K::CreditsApiDailyCapUsd, Scalar::Int(5)),
            (K::HumanReservePct, Scalar::Float(20.0)),
            (K::PremiseReviewAfter, Scalar::Int(1)),
            (K::UiLocale, s("fr")),
            (K::AlertsDesktop, s("true")),
            (K::RunMode, Scalar::Null),
            // A list and a map take their own actions.
            (K::QuotaSaveOrder, s("anthropic")),
            (K::ParserPins, s("claude-v")),
            (K::ParserPins, Scalar::Null),
        ] {
            assert_eq!(change(&inputs, key, &value), None, "{key:?} {value:?}");
        }
        assert_eq!(
            change(&inputs, K::CreditsApiDailyCapUsd, &Scalar::Float(5.0)),
            Some(SettingChange::Neutral)
        );

        // A cap in force that is not a step stays a choice; another number is not one.
        let mut p = Policy::default();
        p.credits.api_daily_cap_usd = 7.5;
        let inputs = SettingsInputs {
            policy: &p,
            roles: &roles,
            vendors: &vendors,
        };
        assert_eq!(
            change(&inputs, K::CreditsApiDailyCapUsd, &Scalar::Float(7.5)),
            Some(SettingChange::Neutral)
        );
        for value in [Scalar::Float(8.0), Scalar::Int(8), Scalar::Float(7.0)] {
            assert_eq!(
                change(&inputs, K::CreditsApiDailyCapUsd, &value),
                None,
                "{value:?}"
            );
        }
    }

    #[test]
    fn the_gate_asks_what_the_row_shows() {
        let p = Policy::default();
        let inputs = SettingsInputs {
            policy: &p,
            roles: &[],
            vendors: &[],
        };
        let need = |params: ActionParams| {
            let setting = setting_change(&inputs, &params);
            params.confirm_need(ConfirmState {
                setting,
                ..ConfirmState::default()
            })
        };
        let set = |key, value| ActionParams::SettingsSet { key, value };
        use SettingKey as K;
        assert_eq!(
            need(set(K::CreditsApiDailyCapUsd, Scalar::Float(10.0))),
            ConfirmNeed::HumanOnly
        );
        assert_eq!(
            need(set(K::CreditsApiDailyCapUsd, Scalar::Float(2.0))),
            ConfirmNeed::Enter
        );
        assert_eq!(
            need(set(K::AllowApiFallback, Scalar::Bool(true))),
            ConfirmNeed::HumanOnly
        );
        assert_eq!(need(set(K::UiLocale, s("ko"))), ConfirmNeed::Enter);
        assert_eq!(need(set(K::Arena, s("off"))), ConfirmNeed::Enter);
        assert_eq!(
            need(set(K::RunMode, s("unattended"))),
            ConfirmNeed::HumanOnly
        );
        // Refused when it runs: never less than the human-only modal before that.
        assert_eq!(
            need(set(K::CreditsApiDailyCapUsd, Scalar::Float(7.0))),
            ConfirmNeed::HumanOnly
        );
        assert_eq!(
            need(set(K::QuotaSaveOrder, s("google"))),
            ConfirmNeed::HumanOnly
        );
        assert_eq!(
            setting_change(
                &inputs,
                &ActionParams::SettingsSetList {
                    key: K::QuotaSaveOrder,
                    values: vec!["google".into()],
                }
            ),
            SettingChange::Neutral
        );
    }

    fn req(params: ActionParams) -> ActionRequest {
        ActionRequest {
            request_id: "r1".to_string(),
            action: params.action(),
            item_id: None,
            target: None,
            params,
            expect: orch_contract::Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        }
    }

    fn connected() -> (Vec<RoleRouteView>, Vec<String>) {
        let route = |role: &str, order: &[&str]| RoleRouteView {
            role: role.into(),
            order: order.iter().map(|o| (*o).to_string()).collect(),
            active: Vec::new(),
            models: Vec::new(),
            skipped: Vec::new(),
            running_attempts: 0,
        };
        (
            vec![
                route("build", &["claude-b", "agy-b"]),
                route("verify", &["agy-v"]),
            ],
            vec!["anthropic".to_string(), "google".to_string()],
        )
    }

    #[test]
    fn a_request_that_does_not_fit_its_row_is_a_bad_request() {
        let p = Policy::default();
        let (roles, vendors) = connected();
        let inputs = SettingsInputs {
            policy: &p,
            roles: &roles,
            vendors: &vendors,
        };
        let down = |params| refusal(&inputs, JudgeDiversity::CrossVendor, &req(params));
        use SettingKey as K;
        let list = |key, values: &[&str]| ActionParams::SettingsSetList {
            key,
            values: values.iter().map(|v| (*v).to_string()).collect(),
        };
        let pin = |role: &str, id: Option<&str>| ActionParams::SettingsPin {
            role: role.into(),
            offering_id: id.map(str::to_owned),
        };
        let bad = Some(Refusal::BadRequest);
        for (params, want) in [
            (list(K::QuotaSaveOrder, &["google", "anthropic"]), None),
            (list(K::QuotaSaveOrder, &[]), None),
            (list(K::QuotaSaveOrder, &["google", "google"]), bad),
            (list(K::QuotaSaveOrder, &["openai"]), bad),
            (list(K::ParserPins, &["agy-b"]), bad),
            (pin("build", Some("agy-b")), None),
            (pin("build", None), None),
            (pin("build", Some("agy-v")), bad),
            (pin("plan", None), bad),
            (
                ActionParams::SettingsSet {
                    key: K::CreditsApiDailyCapUsd,
                    value: Scalar::Float(7.0),
                },
                bad,
            ),
            (
                ActionParams::SettingsSet {
                    key: K::UiLocale,
                    value: s("ko"),
                },
                None,
            ),
            (
                ActionParams::Pause {
                    scope: "all".into(),
                    target: None,
                },
                None,
            ),
        ] {
            assert_eq!(down(params.clone()), want, "{params:?}");
        }
        let ok = ActionParams::SettingsSet {
            key: K::UiLocale,
            value: s("ko"),
        };
        let mut aimed = req(ok.clone());
        aimed.target = Some(TargetRef::new(Kind::Card, "C00001").unwrap());
        assert_eq!(refusal(&inputs, JudgeDiversity::CrossVendor, &aimed), bad);
        let mut item = req(ok);
        item.item_id = Some("x".into());
        assert_eq!(refusal(&inputs, JudgeDiversity::CrossVendor, &item), bad);
    }

    #[test]
    fn unattended_and_main_with_a_single_judge_are_refused() {
        let mut p = Policy::default();
        let inputs = SettingsInputs {
            policy: &p,
            roles: &[],
            vendors: &[],
        };
        let set = |key, value: &str| {
            req(ActionParams::SettingsSet {
                key,
                value: s(value),
            })
        };
        use JudgeDiversity as J;
        use SettingKey as K;
        let refused = Some(Refusal::Refused);
        for judge in [
            J::CrossVendor,
            J::SameVendorDiffModel,
            J::SingleModel,
            J::None,
        ] {
            assert_eq!(
                refusal(&inputs, judge, &set(K::RunMode, "unattended")),
                refused
            );
            let single = matches!(judge, J::SingleModel | J::None);
            assert_eq!(
                refusal(&inputs, judge, &set(K::LandingDefault, "main")),
                single.then_some(Refusal::Refused),
                "{judge:?}"
            );
            assert_eq!(
                refusal(&inputs, judge, &set(K::LandingDefault, "draft_pr")),
                None
            );
        }
        // Back to the foreground is a settings change like any other.
        p.run.mode = RunMode::Unattended;
        let inputs = SettingsInputs {
            policy: &p,
            roles: &[],
            vendors: &[],
        };
        assert_eq!(
            refusal(&inputs, J::SingleModel, &set(K::RunMode, "foreground")),
            None
        );
        assert_eq!(
            (Refusal::Refused.code(), Refusal::Refused.message()),
            ("refused", MessageKey::ErrorRefused)
        );
        assert_eq!(
            (Refusal::BadRequest.code(), Refusal::BadRequest.message()),
            ("bad_request", MessageKey::ErrorBadRequest)
        );
    }

    #[test]
    fn a_weakening_modal_says_what_it_does_and_any_other_names_its_setting() {
        let mut p = Policy::default();
        p.run.mode = RunMode::Unattended;
        p.quota.human_reserve_pct = 20;
        p.seed.guardrails = Guardrails::Light;
        let inputs = SettingsInputs {
            policy: &p,
            roles: &[],
            vendors: &[],
        };
        let label =
            |key, value| op_label(&inputs, &ActionParams::SettingsSet { key, value }).unwrap();
        use MessageKey as M;
        use SettingKey as K;
        let f = Scalar::Float;
        for (key, value, want) in [
            (
                K::ApprovalDefault,
                s("auto"),
                M::ConfirmSettingApprovalDefaultAuto,
            ),
            (
                K::ApprovalDefault,
                s("review_important"),
                M::SettingApprovalDefault,
            ),
            (
                K::RunMode,
                s("foreground"),
                M::ConfirmSettingRunModeForeground,
            ),
            (K::RunMode, s("unattended"), M::SettingRunMode),
            (
                K::HumanReservePct,
                Scalar::Int(10),
                M::ConfirmSettingQuotaHumanReservePctLower,
            ),
            (
                K::HumanReservePct,
                Scalar::Int(30),
                M::SettingQuotaHumanReservePct,
            ),
            (
                K::AllowApiFallback,
                Scalar::Bool(true),
                M::ConfirmSettingCreditsAllowApiFallbackOn,
            ),
            (
                K::AllowApiFallback,
                Scalar::Bool(false),
                M::SettingCreditsAllowApiFallback,
            ),
            (
                K::CreditsApiUseWhen,
                s("always"),
                M::ConfirmSettingCreditsApiUseWhenAlways,
            ),
            (
                K::CreditsApiUseWhen,
                s("after_subscription"),
                M::SettingCreditsApiUseWhen,
            ),
            (
                K::CreditsApiDailyCapUsd,
                f(10.0),
                M::ConfirmSettingCreditsApiDailyCapUsdRaise,
            ),
            (
                K::CreditsApiDailyCapUsd,
                f(2.0),
                M::SettingCreditsApiDailyCapUsd,
            ),
            (
                K::LandingDefault,
                s("main"),
                M::ConfirmSettingLandingDefaultMain,
            ),
            (K::LandingDefault, s("draft_pr"), M::SettingLandingDefault),
            (
                K::SeedGuardrails,
                s("off"),
                M::ConfirmSettingSeedGuardrailsOff,
            ),
            (K::SeedGuardrails, s("strict"), M::SettingSeedGuardrails),
            (K::SeedGuardrails, s("light"), M::SettingSeedGuardrails),
            (K::UiLocale, s("ko"), M::SettingUiLocale),
        ] {
            let got = label(key, value.clone());
            assert_eq!(got.key, want, "{key:?} {value:?}");
            // Each line has the arguments the contract names for it, and no others.
            let names: Vec<&str> = got.args.keys().map(String::as_str).collect();
            assert_eq!(names, want.args(), "{key:?} {value:?}");
        }
        // The new value, as the choice shows it.
        assert_eq!(
            label(K::HumanReservePct, Scalar::Int(10)),
            message(
                M::ConfirmSettingQuotaHumanReservePctLower,
                &[("value", Scalar::Int(10))]
            )
        );
        assert_eq!(
            label(K::CreditsApiDailyCapUsd, f(10.0)),
            message(
                M::ConfirmSettingCreditsApiDailyCapUsdRaise,
                &[("usd", s("10"))]
            )
        );
        p.seed.guardrails = Guardrails::Strict;
        let inputs = SettingsInputs {
            policy: &p,
            roles: &[],
            vendors: &[],
        };
        assert_eq!(
            op_label(
                &inputs,
                &ActionParams::SettingsSet {
                    key: K::SeedGuardrails,
                    value: s("light"),
                }
            )
            .unwrap()
            .key,
            M::ConfirmSettingSeedGuardrailsLight
        );
        let list = ActionParams::SettingsSetList {
            key: K::QuotaSaveOrder,
            values: vec![],
        };
        assert_eq!(
            op_label(&inputs, &list).unwrap().key,
            M::SettingQuotaSaveOrder
        );
        let pin = ActionParams::SettingsPin {
            role: "build".into(),
            offering_id: None,
        };
        assert_eq!(op_label(&inputs, &pin).unwrap().key, M::SettingParserPins);
        let pause = ActionParams::Pause {
            scope: "all".into(),
            target: None,
        };
        assert_eq!(op_label(&inputs, &pause), None);
        // Every key has its label, and only its own.
        for row in rows(&p, &[], &[]) {
            let name = serde_json::to_value(setting_label(row.key)).unwrap();
            assert_eq!(name, format!("setting.{}", row.key.as_str()));
        }
    }

    #[test]
    fn fractional_verify_share_keeps_a_distinct_label_from_nearby_whole_steps() {
        let mut p = Policy::default();
        p.quality.verify_share_target = 0.704;
        let inputs = SettingsInputs {
            policy: &p,
            roles: &[],
            vendors: &[],
        };
        let row = setting_rows(&inputs)
            .into_iter()
            .find(|r| r.key == SettingKey::VerifyShareTarget)
            .unwrap();
        assert_eq!(row.value, Scalar::Float(0.704));
        let labels: Vec<(&Scalar, &Scalar)> = row
            .options
            .iter()
            .map(|o| {
                assert_eq!(o.label.key, MessageKey::ValuePercent);
                (&o.value, &o.label.args["value"])
            })
            .collect();
        assert_eq!(
            labels,
            vec![
                (&Scalar::Float(0.5), &Scalar::Int(50)),
                (&Scalar::Float(0.6), &Scalar::Int(60)),
                (&Scalar::Float(0.7), &Scalar::Int(70)),
                (&Scalar::Float(0.704), &Scalar::Str("70.4".into())),
                (&Scalar::Float(0.8), &Scalar::Int(80)),
            ]
        );
        for value in [0.7, 0.704] {
            let params = ActionParams::SettingsSet {
                key: SettingKey::VerifyShareTarget,
                value: Scalar::Float(value),
            };
            assert_eq!(setting_change(&inputs, &params), SettingChange::Neutral);
        }
        assert_eq!(
            setting_change(
                &inputs,
                &ActionParams::SettingsSet {
                    key: SettingKey::VerifyShareTarget,
                    value: Scalar::Float(0.705),
                }
            ),
            SettingChange::Weakens
        );
        assert_eq!(percent(0.57), Scalar::Int(57));
        assert_eq!(percent(0.7005), Scalar::Str("70.05".into()));
        assert_eq!(percent(0.005), Scalar::Str("0.5".into()));
        assert_eq!(percent(1.0), Scalar::Int(100));
    }
}
