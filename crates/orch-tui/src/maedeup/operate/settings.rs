//! `o`: the engine's settings, with the CLIs and the routes that they run (DESIGN.md §23.3). A
//! page names a setting and its new value. The engine grades the change and asks for the
//! confirmation, the person's own one where a protection gets weaker.
use super::{
    P, T, doctor,
    draw::{Sheet, list},
    estimate,
    over::{Move, Page, Side, reload},
    page::{Lines, Look, Request, Step},
    running,
};
use crate::{
    i18n,
    maedeup::{
        mapping::{notice, plain, route_and_id},
        theme::*,
    },
};
use orch_contract::{
    CliDetect, Locale, LoginState, MessageKey, MessageRef, PromoteStep, PromoteStepState, Scalar,
    SettingKey as K, SettingRow, SettingShape, SettingsView, Snapshot, StepStatus,
};
use ratatui::{crossterm::event::KeyCode, style::Color, text::Line};
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// The nine items of §23.3, each behind its number.
const ITEMS: [T; 9] = [
    T::ItemCli,
    T::ItemModels,
    T::ItemApproval,
    T::ItemRunMode,
    T::ItemLimits,
    T::Skills,
    T::ItemLanding,
    T::ItemScreen,
    T::ItemQuality,
];

/// The place of the limits in [`ITEMS`]. What is used of each account stands there too.
const LIMITS: usize = 4;

/// The place of the run mode, with the steps to unattended mode below it (§23.2).
const RUN_MODE: usize = 3;

/// Which item a setting belongs to, and what it does.
fn item(key: K) -> (usize, Option<T>) {
    let (item, what) = match key {
        K::CreditsApiDailyCapUsd => (0, T::WhatApiCap),
        K::CreditsApiUseWhen => (0, T::WhatApiWhen),
        K::ParserEnabled => (1, T::WhatParser),
        K::ParserPins => (1, T::WhatPins),
        K::ApprovalDefault => (2, T::WhatApproval),
        K::RunMode => (RUN_MODE, T::WhatRunMode),
        K::HumanReservePct => (4, T::WhatReserve),
        K::QuotaSaveOrder => (4, T::WhatSaveOrder),
        K::AllowApiFallback => (4, T::WhatFallback),
        K::MemoryMaxWorkers => (4, T::WhatWorkers),
        K::SkillsAutoScan => (5, T::WhatSkillScan),
        K::LandingDefault => (6, T::WhatLanding),
        K::AlertsDesktop => (6, T::WhatAlerts),
        K::UiLocale => (7, T::WhatLocale),
        K::UiMouse => (7, T::WhatMouse),
        K::SeedGuardrails => (8, T::WhatGuardrails),
        K::PremiseReviewAfter => (8, T::WhatPremise),
        K::Arena => (8, T::WhatArena),
        K::VerifyShareTarget => (8, T::WhatVerifyShare),
        // A setting of a newer engine still has its name, its value and its choices.
        _ => return (8, None),
    };
    (item, Some(what))
}

enum Kind {
    Cli(CliDetect),
    /// A route, and why no work goes to it now.
    Route(String, Option<MessageRef>),
    Set(SettingRow),
    Step(PromoteStepState),
    Doctor,
    Skills,
    Display,
}

struct Row {
    item: usize,
    name: String,
    kind: Kind,
}

pub(super) fn look() -> Look {
    Look::Query("settings", json!({}))
}

fn read(v: &Side) -> Option<SettingsView> {
    serde_json::from_value(v.json()?.clone()).ok()
}

fn turned_off(why: Option<&MessageRef>) -> bool {
    why.is_some_and(|m| m.key == MessageKey::RouteSkipTurnedOff)
}

/// Every route that a role names. One that is turned off is off for all of them. Another
/// reason counts only where no role can use the route.
fn routes(s: &Snapshot) -> Vec<(String, Option<MessageRef>)> {
    let mut all: Vec<(String, Option<MessageRef>)> = Vec::new();
    for role in &s.orchestration.roles {
        let skipped = role.skipped.iter().map(|skip| &skip.offering_id);
        for id in role.order.iter().chain(skipped) {
            let mut skips = role.skipped.iter();
            let why = skips.find(|skip| skip.offering_id == *id);
            let why = why.map(|skip| skip.reason.clone());
            match all.iter_mut().find(|(known, _)| known == id) {
                None => all.push((id.clone(), why)),
                Some((_, old)) => {
                    if turned_off(why.as_ref()) || (why.is_none() && !turned_off(old.as_ref())) {
                        *old = why;
                    }
                }
            }
        }
    }
    all
}

fn table(v: &Side) -> Vec<Row> {
    let row = |item, name: String, kind| Row { item, name, kind };
    let mut rows = Vec::new();
    if v.found.is_none() && !v.failed {
        // The rows come all at once, so that the first one is selected.
        return rows;
    }
    let view = read(v);
    let (clis, settings, steps) =
        view.map_or_else(Default::default, |v| (v.clis, v.rows, v.promote));
    rows.extend(
        clis.into_iter()
            .map(|c| row(0, format!("cli:{}", c.harness), Kind::Cli(c))),
    );
    rows.extend(
        routes(v.s)
            .into_iter()
            .map(|(id, why)| row(0, format!("route:{id}"), Kind::Route(id, why))),
    );
    rows.extend(settings.into_iter().map(|set| {
        let name = format!("set:{}", set.key.as_str());
        row(item(set.key).0, name, Kind::Set(set))
    }));
    rows.extend(steps.into_iter().map(|step| {
        let name = format!("step:{}", step.step.as_str());
        row(RUN_MODE, name, Kind::Step(step))
    }));
    rows.push(row(0, "doctor".into(), Kind::Doctor));
    rows.push(row(5, "skills".into(), Kind::Skills));
    rows.push(row(7, "display".into(), Kind::Display));
    rows.sort_by_key(|r| r.item);
    rows
}

pub(super) fn rows(v: &Side) -> Vec<String> {
    table(v).into_iter().map(|r| r.name).collect()
}

/// The settings do not come with the feed, but the state of the routes does.
pub(super) fn content(v: &Side) -> Value {
    json!({ "found": v.json(), "failed": v.failed, "routes": routes(v.s) })
}

fn name(l: Locale, key: K) -> String {
    let message = json!({ "key": format!("setting.{}", key.as_str()) });
    serde_json::from_value(message).map_or_else(|_| key.as_str().into(), |m| notice(l, &m))
}

/// A choice as the engine names it, but a route by its name too.
fn choice(l: Locale, label: &MessageRef) -> String {
    match (label.key, label.args.get("offering_id")) {
        (MessageKey::ValueOffering, Some(Scalar::Str(id))) => {
            T::StopRoute.fill(l, &[("name", &route_and_id(l, id))])
        }
        _ => notice(l, label),
    }
}

fn value(l: Locale, row: &SettingRow) -> String {
    let named = |value: &Scalar| {
        let option = row.options.iter().find(|o| o.value == *value);
        option.map_or_else(
            || plain(&i18n::format_value(value)),
            |o| choice(l, &o.label),
        )
    };
    match row.key.shape() {
        SettingShape::Scalar => named(&row.value),
        SettingShape::List => {
            let ids = row.list.iter().map(|id| named(&Scalar::Str(id.clone())));
            list(ids, T::NotSet.text(l))
        }
        SettingShape::Map => {
            let pins = row
                .map
                .iter()
                .map(|(role, id)| format!("{role} {}", route_and_id(l, id)));
            list(pins, T::NotPinned.text(l))
        }
    }
}

/// The value that a step can keep for the person, and what its key says.
fn kept(step: PromoteStep) -> Option<(&'static str, T)> {
    match step {
        PromoteStep::SetupToken => Some(("claude-setup-token", T::PutToken)),
        PromoteStep::Webhook => Some(("webhook", T::PutAddress)),
        _ => None,
    }
}

fn step(l: Locale, state: &PromoteStepState) -> (String, Color) {
    let label = json!({ "key": format!("onboard.promote_step.{}", state.step.as_str()) });
    let label = serde_json::from_value(label)
        .map_or_else(|_| state.step.as_str().into(), |m| notice(l, &m));
    let (status, color) = match state.status {
        StepStatus::Pending => (T::StepPending, TEXT),
        StepStatus::Running => (T::StepRunning, TEXT),
        StepStatus::Ok => (T::StepOk, TEXT),
        StepStatus::Failed => (T::StepFailed, RED),
        StepStatus::Skipped => (T::StepSkipped, MUTED),
        _ => (T::StepPending, MUTED),
    };
    let mut parts = vec![label, status.text(l).into()];
    parts.extend(state.detail.as_ref().map(|m| notice(l, m)));
    (parts.join(" · "), color)
}

/// Whether the person has to log in before anything can run on this CLI.
fn signed_out(c: &CliDetect) -> bool {
    c.login == LoginState::Missing && c.adapter == "available"
}

/// Why the engine takes no change of this setting now.
fn locked(l: Locale, row: &SettingRow, out: &mut Lines) {
    if let Some(why) = &row.disabled_reason {
        let text = format!("     {} · {}", T::SettingLocked.text(l), notice(l, why));
        out.push(Line::from(span(text, GOLD)));
    }
}

pub(super) fn list_sheet(v: &Side) -> Sheet {
    let l = v.l;
    let (mut lines, mut focus, mut last) = (Lines::new(), None, None);
    if read(v).is_none() {
        lines.push(v.pending(T::SettingsFailed));
    }
    for (i, row) in table(v).iter().enumerate() {
        if last.replace(row.item) != Some(row.item) {
            let title = format!("{}  {}", row.item + 1, ITEMS[row.item].text(l));
            lines.push(Line::from(span(title, GEMINI)));
            if row.item == LIMITS {
                let used = format!("    {}", estimate::limits(l, &v.s.limits));
                lines.push(Line::from(span(used, MUTED)));
            }
        }
        let start = lines.len();
        let picked = i == v.row;
        let (text, color, does) = match &row.kind {
            Kind::Cli(c) => {
                let (text, color) = doctor::cli(l, c);
                let does = if signed_out(c) {
                    T::Connect
                } else {
                    T::Recheck
                };
                (text, color, does)
            }
            Kind::Step(state) => {
                let (text, color) = step(l, state);
                (text, color, T::RunStep)
            }
            Kind::Route(id, why) => {
                let state = match why {
                    Some(why) => notice(l, why),
                    None => T::RouteOn.text(l).into(),
                };
                let does = if turned_off(why.as_ref()) {
                    T::TurnOn
                } else {
                    T::TurnOff
                };
                let color = if why.is_some() { GOLD } else { TEXT };
                (format!("{} · {state}", route_and_id(l, id)), color, does)
            }
            Kind::Set(set) => {
                let text = format!("{}  {}", name(l, set.key), value(l, set));
                (text, TEXT, T::Change)
            }
            Kind::Doctor => (T::Doctor.text(l).into(), TEXT, T::RowOpen),
            Kind::Skills => (T::SkillsList.text(l).into(), TEXT, T::RowOpen),
            Kind::Display => (T::DisplayHere.text(l).into(), TEXT, T::RowOpen),
        };
        let mark = if picked { "▸" } else { " " };
        let mut spans = vec![span(
            format!("  {mark} {text}"),
            if picked { WHITE } else { color },
        )];
        let locks = matches!(&row.kind, Kind::Set(set) if set.disabled_reason.is_some());
        if picked && !locks && (v.writable || does == T::RowOpen) {
            spans.push(span(format!("  · Enter {}", does.text(l)), GOLD));
            if let Kind::Step(state) = &row.kind
                && let Some((_, put)) = kept(state.step)
            {
                spans.push(span(format!(" · c {}", put.text(l)), GOLD));
            }
        }
        lines.push(Line::from(spans));
        if let Kind::Set(set) = &row.kind {
            locked(l, set, &mut lines);
        }
        if picked {
            focus = Some((start, lines.len()));
        }
    }
    Sheet {
        head: T::Settings.text(l).into(),
        about: T::SettingsAbout.text(l).into(),
        note: None,
        keys: T::KeysSettings,
        lines,
        focus,
    }
}

/// One choice of a setting, with the request that takes it.
struct Choice {
    name: String,
    /// The role that it is for.
    role: Option<String>,
    label: MessageRef,
    now: bool,
    weakens: bool,
    params: P,
}

/// The vendors with `first` at the front, then the saved order, then what it does not name. A
/// vendor without a connection has no option and cannot be sent.
fn order(row: &SettingRow, first: &str) -> Vec<String> {
    let offered = row.options.iter().filter_map(|o| match &o.value {
        Scalar::Str(id) => Some(id.as_str()),
        _ => None,
    });
    let offered: Vec<_> = offered.collect();
    let saved = row.list.iter().map(String::as_str);
    let saved = saved.filter(|id| offered.contains(id));
    let mut values = vec![first.to_owned()];
    for id in saved.chain(offered.iter().copied()) {
        if !values.iter().any(|known| known == id) {
            values.push(id.to_owned());
        }
    }
    values
}

fn choices(row: &SettingRow) -> Vec<Choice> {
    row.options
        .iter()
        .filter_map(|o| {
            let (name, now, params) = match (row.key.shape(), &o.value, &o.entry) {
                (SettingShape::Scalar, value, _) => (
                    i18n::format_value(value).into_owned(),
                    row.value == *value,
                    P::SettingsSet {
                        key: row.key,
                        value: value.clone(),
                    },
                ),
                (SettingShape::List, Scalar::Str(id), _) => {
                    let values = order(row, id);
                    (
                        id.clone(),
                        row.list == values,
                        P::SettingsSetList {
                            key: row.key,
                            values,
                        },
                    )
                }
                (SettingShape::Map, value, Some(role)) => {
                    let offering_id = match value {
                        Scalar::Str(id) => Some(id.clone()),
                        _ => None,
                    };
                    (
                        format!("{role}/{}", i18n::format_value(value)),
                        row.map.get(role) == offering_id.as_ref(),
                        P::SettingsPin {
                            role: role.clone(),
                            offering_id,
                        },
                    )
                }
                _ => return None,
            };
            Some(Choice {
                name,
                role: o.entry.clone(),
                label: o.label.clone(),
                now,
                weakens: o.security == "weaken",
                params,
            })
        })
        .collect()
}

fn one(v: &Side, key: K) -> Option<SettingRow> {
    read(v)?.rows.into_iter().find(|row| row.key == key)
}

pub(super) fn choice_rows(v: &Side, key: K) -> Vec<String> {
    let row = one(v, key);
    let all = row.iter().flat_map(choices);
    all.map(|c| c.name).collect()
}

pub(super) fn sheet(v: &Side, key: K) -> Sheet {
    let l = v.l;
    let (mut lines, mut focus) = (Lines::new(), None);
    let row = one(v, key);
    match &row {
        None => lines.push(v.pending(T::SettingsFailed)),
        Some(row) => {
            let now = format!("{}  {}", T::ValueNow.text(l), value(l, row));
            lines.push(Line::from(span(now, TEXT)));
            locked(l, row, &mut lines);
            lines.push(Line::default());
            let mut role = None;
            for (i, c) in choices(row).iter().enumerate() {
                if c.role.is_some() && role != c.role {
                    lines.push(Line::from(span(
                        plain(c.role.as_deref().unwrap_or_default()),
                        GEMINI,
                    )));
                    role.clone_from(&c.role);
                }
                let picked = i == v.row;
                if picked {
                    focus = Some((lines.len(), lines.len() + 1));
                }
                let mark = if picked { "▸" } else { " " };
                let dot = if c.now { "●" } else { "○" };
                let mut spans = vec![span(
                    format!("{mark} {dot} {}", choice(l, &c.label)),
                    if picked { WHITE } else { TEXT },
                )];
                if key.shape() == SettingShape::List && picked && !c.now {
                    spans.push(span(format!("  · {}", T::SpendFirst.text(l)), MUTED));
                }
                if c.weakens {
                    spans.push(span(format!("  · {}", T::LessSafe.text(l)), GOLD));
                }
                lines.push(Line::from(spans));
            }
        }
    }
    Sheet {
        head: format!("{} · {}", T::Settings.text(l), name(l, key)),
        about: item(key).1.map_or("", |what| what.text(l)).into(),
        note: None,
        keys: T::KeysSetting,
        lines,
        focus,
    }
}

fn anywhere(v: &Side, params: P) -> Move {
    Move::Step(Step::Send(running::anywhere(v.s, params)))
}

fn send(params: P) -> Move {
    Move::Step(Step::Send(Box::new(Request::alone(params))))
}

pub(super) fn list_key(v: &Side, code: KeyCode) -> Move {
    let mut rows = table(v);
    if let KeyCode::Char(c @ '1'..='9') = code {
        let item = c as usize - '1' as usize;
        let at = rows.iter().position(|r| r.item == item);
        return at.map_or(Move::Step(Step::Nothing), Move::Row);
    }
    if v.row >= rows.len() {
        return reload(v, code);
    }
    match (rows.swap_remove(v.row).kind, code) {
        (_, KeyCode::Enter | KeyCode::Char(' ' | 'c')) if !v.row_shown => Move::Step(Step::ShowRow),
        (Kind::Cli(c), KeyCode::Enter) if signed_out(&c) => {
            anywhere(v, P::CredConnect { harness: c.harness })
        }
        (Kind::Cli(c), KeyCode::Enter) => send(P::CliRecheck { harness: c.harness }),
        (Kind::Step(state), KeyCode::Enter) => anywhere(v, P::SettingsPromote { step: state.step }),
        (Kind::Step(state), KeyCode::Char('c')) => match kept(state.step) {
            Some((kind, _)) => anywhere(
                v,
                P::CredConnect {
                    harness: kind.into(),
                },
            ),
            None => reload(v, code),
        },
        (Kind::Route(offering_id, why), KeyCode::Enter | KeyCode::Char(' ')) => {
            send(if turned_off(why.as_ref()) {
                P::OfferingEnable { offering_id }
            } else {
                P::OfferingDisable { offering_id }
            })
        }
        (Kind::Set(row), KeyCode::Enter | KeyCode::Char(' ')) if row.disabled_reason.is_some() => {
            Move::Step(Step::Tell(T::SettingLocked))
        }
        (Kind::Set(row), KeyCode::Char(' ')) if row.key.shape() == SettingShape::Scalar => {
            let mut other = choices(&row);
            other.retain(|c| !c.now);
            match (other.pop(), other.pop()) {
                // One other value is a switch. More need the page of the setting.
                (Some(only), None) => send(only.params),
                _ => Move::Open(Page::Setting(row.key)),
            }
        }
        (Kind::Set(row), KeyCode::Enter | KeyCode::Char(' ')) => Move::Open(Page::Setting(row.key)),
        (Kind::Doctor, KeyCode::Enter) => Move::Open(Page::Doctor),
        (Kind::Skills, KeyCode::Enter) => Move::Open(Page::Skills(BTreeSet::new())),
        (Kind::Display, KeyCode::Enter) => Move::Display,
        _ => reload(v, code),
    }
}

pub(super) fn key(v: &Side, key: K, code: KeyCode) -> Move {
    let picked = one(v, key).and_then(|row| {
        let choice = choices(&row).into_iter().nth(v.row)?;
        Some((choice, row.disabled_reason.is_some()))
    });
    match (code, picked) {
        (KeyCode::Enter | KeyCode::Char(' '), Some(_)) if !v.row_shown => Move::Step(Step::ShowRow),
        (KeyCode::Enter | KeyCode::Char(' '), Some((_, true))) => {
            Move::Step(Step::Tell(T::SettingLocked))
        }
        (KeyCode::Enter | KeyCode::Char(' '), Some((c, _))) if c.now => {
            Move::Step(Step::Tell(T::SameValue))
        }
        (KeyCode::Enter | KeyCode::Char(' '), Some((c, _))) => send(c.params),
        _ => reload(v, code),
    }
}
