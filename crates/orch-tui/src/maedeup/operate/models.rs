//! Which model works on a goal (`w`, DESIGN.md §25.2) or on one card (`Space`, §25.4). What a
//! choice comes to is the engine's answer to `orchestration`, asked anew after every change on
//! the page, so that it is on the screen before the choice is sent.
use super::{
    P, T,
    draw::{Sheet, labelled},
    makeup::role_name,
    over::{Move, Page, Side, reload},
    page::{Lines, Look, Request, Step},
    peek::model,
};
use crate::maedeup::{
    mapping::{notice, plain, word},
    theme::*,
};
use orch_contract::{
    CardState, Difficulty, GoalModelOverride, GoalPhase, Locale, MessageKey, MessageRef, ModelInfo,
    ModelPreset, OrchestrationView, PlanPreview, RoleRouteView, Scalar, SettingKey, SettingOption,
    SettingsView, Snapshot,
};
use ratatui::{crossterm::event::KeyCode, text::Line};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// The companies whose models the control files can name (§4.2).
const VENDORS: [&str; 3] = ["anthropic", "google", "openai"];

/// A choice that is not sent yet. `None`: the person changed nothing on the page.
pub(super) type Draft = Option<GoalModelOverride>;

/// What the page of a goal knew when the choice on it was made.
#[derive(Clone, Default, PartialEq)]
pub(super) struct Seen {
    /// The companies that the settings named.
    companies: Vec<String>,
    /// The company of every route that could work when a choice was made. A route that cannot
    /// work is named without its company.
    routes: BTreeMap<String, String>,
}

pub(super) fn difficulty(l: Locale, how: Difficulty) -> &'static str {
    match how {
        Difficulty::Easy => T::DifficultyEasy.text(l),
        Difficulty::Medium => T::DifficultyMedium.text(l),
        Difficulty::Hard => T::DifficultyHard.text(l),
        _ => how.as_str(),
    }
}

// ------------------------------------------------------------------------------- the plan's cards

/// A card of a goal that a model can be chosen for.
struct Row<'a> {
    id: &'a str,
    title: String,
    difficulty: Option<Difficulty>,
    route: Option<&'a str>,
    model: Option<&'a ModelInfo>,
}

/// The cards of a plan while it waits for its launch.
fn cards<'a>(s: &'a Snapshot, goal: &str) -> Vec<Row<'a>> {
    let l = s.modes.locale;
    let mut plans = s.phase0.iter().filter(|p| p.goal_id == goal);
    let plan = plans.find_map(|p| p.plan.as_ref());
    let cards = plan.into_iter().flat_map(|plan| &plan.cards);
    cards
        .filter_map(|c| {
            Some(Row {
                id: c.card_id.as_deref()?,
                title: labelled(l, &c.title),
                difficulty: c.difficulty,
                route: c.route.as_deref(),
                model: c.model.as_ref(),
            })
        })
        .collect()
}

pub(super) fn plan_rows(v: &Side, goal: &str) -> Vec<String> {
    let rows = cards(v.s, goal).into_iter();
    rows.map(|c| c.id.to_owned()).collect()
}

pub(super) fn plan_content(v: &Side, goal: &str) -> Value {
    let rows = cards(v.s, goal).into_iter();
    json!(rows.map(|c| (c.id, c.title, c.route)).collect::<Vec<_>>())
}

pub(super) fn plan_sheet(v: &Side, goal: &str) -> Sheet {
    let l = v.l;
    let (mut lines, mut focus) = (Lines::new(), None);
    let rows = cards(v.s, goal);
    if rows.is_empty() {
        lines.push(Line::from(span(T::PlanStarted.text(l), MUTED)));
    }
    let skills = |id: &str| {
        let mut cards =
            v.s.phase0
                .iter()
                .flat_map(|p| &p.plan)
                .flat_map(|p| &p.cards);
        let card = cards.find(|c| c.card_id.as_deref() == Some(id))?;
        card.skills.as_ref().filter(|s| !s.is_empty())
    };
    for (i, c) in rows.iter().enumerate() {
        let picked = i == v.row;
        let start = lines.len();
        let mark = if picked { "▸" } else { " " };
        let mut text = format!("{mark} {}  {}", plain(c.id), c.title);
        if let Some(how) = c.difficulty {
            text.push_str(&format!(" · {}", difficulty(l, how)));
        }
        lines.push(Line::from(span(text, if picked { WHITE } else { TEXT })));
        let who = match (c.route, c.model) {
            (Some(id), Some(m)) => format!("{} · {}", model(l, m), plain(id)),
            _ => T::NoModelNow.text(l).into(),
        };
        lines.push(Line::from(span(format!("      {who}"), MUTED)));
        if let Some(skills) = skills(c.id) {
            let text = format!("      {}: {}", T::Skills.text(l), plain(&skills.join(", ")));
            lines.push(Line::from(span(text, MUTED)));
        }
        if picked {
            focus = Some((start, lines.len()));
        }
    }
    Sheet {
        head: T::PlanModels.text(l).into(),
        about: T::PlanModelsAbout.text(l).into(),
        note: None,
        keys: T::KeysPlanModels,
        lines,
        focus,
    }
}

pub(super) fn plan_key(v: &Side, goal: &str, code: KeyCode) -> Move {
    let rows = cards(v.s, goal);
    match (code, rows.get(v.row)) {
        (KeyCode::Enter | KeyCode::Char(' '), Some(_)) if !v.row_shown => Move::Step(Step::ShowRow),
        (KeyCode::Enter | KeyCode::Char(' '), Some(c)) => {
            Move::Open(Page::CardModel(c.id.to_owned()))
        }
        _ => Move::Step(Step::Nothing),
    }
}

// --------------------------------------------------------------------------------------- one card

pub(super) fn card_look(card: &str) -> Look {
    Look::Query("orchestration", json!({ "card_id": card }))
}

/// The routes of the card's role, as the engine has them for this card.
fn options(v: &Side) -> Option<RoleRouteView> {
    let view: OrchestrationView = serde_json::from_value(v.json()?.clone()).ok()?;
    view.roles.into_iter().next()
}

/// The route that the card takes as things are.
fn route_now<'a>(s: &'a Snapshot, card: &str) -> Option<&'a str> {
    let mut plans = s.phase0.iter().flat_map(|p| &p.plan);
    let of_plan = |p: &'a PlanPreview| {
        let mut cards = p.cards.iter();
        cards.find(|c| c.card_id.as_deref() == Some(card))
    };
    match s.cards.iter().find(|c| c.card_id == card) {
        Some(row) => row.route.as_deref(),
        None => plans.find_map(of_plan)?.route.as_deref(),
    }
}

pub(super) fn card_rows(v: &Side) -> Vec<String> {
    options(v).map(|r| r.order).unwrap_or_default()
}

pub(super) fn card_content(v: &Side, card: &str) -> Value {
    json!({ "found": v.json(), "failed": v.failed, "now": route_now(v.s, card) })
}

pub(super) fn card_sheet(v: &Side, card: &str) -> Sheet {
    let l = v.l;
    let (mut lines, mut focus) = (Lines::new(), None);
    let Some(role) = options(v) else {
        lines.push(v.pending(T::ModelsFailed));
        return card_page(l, card, lines, focus);
    };
    let now = route_now(v.s, card);
    for (i, id) in role.order.iter().enumerate() {
        let picked = i == v.row;
        let mark = if picked { "▸" } else { " " };
        let dot = if now == Some(id) { "●" } else { "○" };
        let at = role.active.iter().position(|a| a == id);
        let info = at.and_then(|at| role.models.get(at));
        let skip = role.skipped.iter().find(|s| s.offering_id == *id);
        let (what, color) = match (info, skip) {
            (Some(m), _) => (format!("{} · {}", model(l, m), plain(id)), TEXT),
            (_, Some(skip)) => (format!("{} · {}", plain(id), notice(l, &skip.reason)), GOLD),
            _ => (plain(id), TEXT),
        };
        if picked {
            focus = Some((lines.len(), lines.len() + 1));
        }
        lines.push(Line::from(span(
            format!("{mark} {dot} {what}"),
            if picked { WHITE } else { color },
        )));
    }
    let runs = v.s.cards.iter().find(|c| c.card_id == card);
    if runs.is_some_and(|c| c.state == CardState::Running) {
        lines.push(Line::default());
        lines.push(Line::from(span(T::ModelNextTry.text(l), MUTED)));
    }
    card_page(l, card, lines, focus)
}

fn card_page(l: Locale, card: &str, lines: Lines, focus: Option<(usize, usize)>) -> Sheet {
    Sheet {
        head: format!("{} · {}", T::CardModel.text(l), plain(card)),
        about: T::CardModelAbout.text(l).into(),
        note: None,
        keys: T::KeysCardModel,
        lines,
        focus,
    }
}

pub(super) fn card_key(v: &Side, card: &str, code: KeyCode) -> Move {
    let role = options(v);
    let picked = role.as_ref().and_then(|r| Some((r, r.order.get(v.row)?)));
    match (code, picked) {
        (KeyCode::Enter | KeyCode::Char(' '), Some(_)) if !v.row_shown => Move::Step(Step::ShowRow),
        // The reason stands beside the route.
        (KeyCode::Enter | KeyCode::Char(' '), Some((role, id))) if !role.active.contains(id) => {
            Move::Step(Step::Tell(T::ModelNotNow))
        }
        // The one that is there already can be picked too: it then stays.
        (KeyCode::Enter | KeyCode::Char(' '), Some((_, id))) => {
            Move::Step(Step::Send(Box::new(Request::alone(P::CardSetModel {
                card_id: card.to_owned(),
                offering_id: id.clone(),
            }))))
        }
        _ => reload(v, code),
    }
}

// ---------------------------------------------------------------------------------------- a goal

pub(super) fn goal_look(goal: &str, draft: &Draft) -> Look {
    let args = match draft {
        None => json!({ "goal_id": goal }),
        Some(models) => json!({ "goal_id": goal, "override": models }),
    };
    Look::Models(args)
}

/// The answer to [`goal_look`].
struct Answer {
    /// What the choice comes to.
    view: OrchestrationView,
    /// The routes that the settings pin.
    pins: BTreeMap<String, String>,
    /// The companies with a subscription that the control files use.
    companies: Vec<String>,
}

fn read(v: &Side) -> Option<Answer> {
    let found = v.json()?;
    let settings: SettingsView = serde_json::from_value(found["settings"].clone()).ok()?;
    let row = |key| settings.rows.iter().find(|row| row.key == key);
    let options = row(SettingKey::QuotaSaveOrder).map(|row| &row.options);
    let company = |o: &SettingOption| match &o.value {
        Scalar::Str(id) => Some(id.clone()),
        _ => None,
    };
    Some(Answer {
        view: serde_json::from_value(found["view"].clone()).ok()?,
        pins: row(SettingKey::ParserPins).map_or_else(BTreeMap::new, |row| row.map.clone()),
        companies: options.into_iter().flatten().filter_map(company).collect(),
    })
}

/// The companies of the settings, or the ones `seen` before while a new answer is on its way: the
/// rows must not move under the next key.
fn companies(v: &Side, seen: &Seen) -> Vec<String> {
    read(v).map_or_else(|| seen.companies.clone(), |answer| answer.companies)
}

/// What becomes of a pin of the settings for this goal.
#[derive(Clone, Copy, PartialEq)]
enum Pinned {
    Kept,
    /// Its company is off for the goal.
    LetGo,
    /// The goal takes another route for the role, or the answer does not tell.
    Unsaid,
}

/// Under a pin that holds, the engine names the other routes of the role only to say that their
/// company is off, so none of them can work. A limit or a missing login is named before a company
/// that is off, so the reason of the pinned route alone does not tell.
fn pinned(draft: &Draft, role: &RoleRouteView, id: &str) -> Pinned {
    let models = draft.as_ref();
    let own = models.and_then(|m| m.role_pins.get(&role.role));
    if own.is_some_and(|own| own != id) {
        return Pinned::Unsaid;
    }
    if role.active.iter().any(|a| a == id) {
        return Pinned::Kept;
    }
    let Some(skip) = role.skipped.iter().find(|s| s.offering_id == id) else {
        return Pinned::Unsaid;
    };
    // An engine that names the company of the route leaves nothing to conclude from the others.
    let known = |v: &&String| VENDORS.contains(&v.as_str());
    if let (Some(models), Some(company)) = (models, skip.vendor.as_ref().filter(known)) {
        return match models.enabled_vendors.contains(company) {
            true => Pinned::Kept,
            false => Pinned::LetGo,
        };
    }
    let other = !role.active.is_empty();
    let named = role.active.len() + role.skipped.len();
    let all_on = |m: &GoalModelOverride| m.enabled_vendors.len() == VENDORS.len();
    // The engine stores no choice that leaves a role without a route.
    let company_on = models.is_none_or(all_on) || role.order.len() > 1;
    let off = skip.reason.key == MessageKey::RouteSkipTurnedOff;
    match (other, named) {
        (true, _) => Pinned::LetGo,
        (_, 1) if company_on => Pinned::Kept,
        (_, n) if off && n == role.order.len() => Pinned::LetGo,
        _ => Pinned::Unsaid,
    }
}

/// What the person has before changing anything: every company, and nothing pinned.
fn plainly() -> GoalModelOverride {
    GoalModelOverride {
        preset: ModelPreset::Balanced,
        enabled_vendors: VENDORS.map(str::to_owned).into(),
        allow_api: false,
        allow_free_tier: false,
        role_pins: BTreeMap::new(),
        auto_adjusted: Vec::new(),
        downgraded_same_vendor: false,
    }
}

fn vendor(l: Locale, id: &str) -> String {
    word(
        l,
        match id {
            "anthropic" => MessageKey::ValueVendorAnthropic,
            "google" => MessageKey::ValueVendorGoogle,
            _ => MessageKey::ValueVendorOpenai,
        },
    )
}

/// One line of the page that Space turns on or off.
#[derive(Clone, PartialEq)]
enum Choice {
    Preset(ModelPreset),
    Vendor(&'static str),
    /// A role with a route, or with none to leave it to the engine.
    Pin(String, Option<String>),
}

impl Choice {
    fn name(&self) -> String {
        match self {
            Self::Preset(preset) => format!("preset:{}", preset.as_str()),
            Self::Vendor(vendor) => format!("vendor:{vendor}"),
            Self::Pin(role, id) => format!("pin:{role}:{}", id.as_deref().unwrap_or_default()),
        }
    }

    fn on(&self, models: &GoalModelOverride) -> bool {
        match self {
            Self::Preset(preset) => models.preset == *preset,
            Self::Vendor(vendor) => models.enabled_vendors.iter().any(|v| v == vendor),
            Self::Pin(role, id) => models.role_pins.get(role) == id.as_ref(),
        }
    }

    /// `routes`: the companies of [`Seen`]. The pin of a route whose company nobody told stays.
    fn take(&self, routes: &BTreeMap<String, String>, models: &mut GoalModelOverride) {
        match self {
            Self::Preset(preset) => models.preset = *preset,
            Self::Vendor(vendor) if self.on(models) => {
                models.enabled_vendors.retain(|v| v != vendor);
                let of = |id: &String| routes.get(id).is_some_and(|v| v == vendor);
                models.role_pins.retain(|_, id| !of(id));
            }
            Self::Vendor(vendor) => models.enabled_vendors.push((*vendor).to_owned()),
            Self::Pin(role, Some(id)) => {
                models.role_pins.insert(role.clone(), id.clone());
            }
            Self::Pin(role, None) => {
                models.role_pins.remove(role);
            }
        }
    }
}

/// What the outcome of a choice goes by. The attempts that run say nothing about it.
pub(super) fn routes(s: &Snapshot) -> Value {
    let roles = s.orchestration.roles.iter();
    json!(
        roles
            .map(|r| (&r.role, &r.order, &r.active, &r.models, &r.skipped))
            .collect::<Vec<_>>()
    )
}

/// The routes that can work now, with their models.
fn known(s: &Snapshot) -> Vec<(&String, &ModelInfo)> {
    let roles = s.orchestration.roles.iter();
    roles.flat_map(|r| r.active.iter().zip(&r.models)).collect()
}

/// Whether this company certainly has no route that can work now. A route that cannot work can be
/// named without its company, so this needs every route of every role to be accounted for.
fn no_route(s: &Snapshot, vendor: &str) -> bool {
    let roles = &s.orchestration.roles;
    let told = |r: &RoleRouteView, id: &String| {
        r.active.contains(id) || r.skipped.iter().any(|s| s.offering_id == *id)
    };
    let whole = |r: &RoleRouteView| {
        r.active.len() == r.models.len() && r.order.iter().all(|id| told(r, id))
    };
    !roles.is_empty()
        && roles.iter().all(whole)
        && !known(s).iter().any(|(_, m)| m.vendor == vendor)
}

/// The routes of this company that cannot work now. An older engine names none.
fn passed_over<'a>(s: &'a Snapshot, vendor: &str) -> impl Iterator<Item = &'a MessageRef> {
    let skipped = s.orchestration.roles.iter().flat_map(|r| &r.skipped);
    let own = skipped.filter(move |skip| skip.vendor.as_deref() == Some(vendor));
    own.map(|skip| &skip.reason)
}

/// Each reason why the routes of this company cannot work, once.
fn reasons(l: Locale, s: &Snapshot, vendor: &str) -> Vec<String> {
    let mut all = Vec::new();
    for reason in passed_over(s, vendor) {
        let text = notice(l, reason);
        if !all.contains(&text) {
            all.push(text);
        }
    }
    all
}

/// `companies`: those that the settings name. One of them without a route that can work is there
/// to be turned off too. Where every route can work, one without a route takes no part at all.
fn choices(s: &Snapshot, companies: &[String]) -> Vec<Choice> {
    let known = known(s);
    let blocked = s.orchestration.roles.iter().any(|r| !r.skipped.is_empty());
    let named =
        |v: &str| blocked && companies.iter().any(|c| c == v) || passed_over(s, v).next().is_some();
    let mut all: Vec<Choice> = ModelPreset::ALL.into_iter().map(Choice::Preset).collect();
    let vendors = VENDORS.into_iter();
    let vendors = vendors.filter(|v| named(v) || known.iter().any(|(_, m)| m.vendor == *v));
    all.extend(vendors.map(Choice::Vendor));
    for role in s.orchestration.roles.iter().filter(|r| !r.order.is_empty()) {
        let ids = role.order.iter().map(|id| Some(id.clone()));
        let pins = std::iter::once(None).chain(ids);
        all.extend(pins.map(|id| Choice::Pin(role.role.clone(), id)));
    }
    all
}

pub(super) fn goal_rows(v: &Side, seen: &Seen) -> Vec<String> {
    let all = choices(v.s, &companies(v, seen));
    all.iter().map(Choice::name).collect()
}

/// How many cards of the goal still have work to come, as its page counts them.
fn cards_left(s: &Snapshot, goal: &str) -> usize {
    let open = |c: &&orch_contract::CardRow| {
        c.goal_id == goal
            && !matches!(
                c.state,
                CardState::Merged | CardState::Pinned | CardState::Cancelled
            )
    };
    match s.cards.iter().filter(open).count() {
        0 => cards(s, goal).len(),
        n => n,
    }
}

/// The model each role comes to, and what the person has to know of it before Enter.
fn outcome(v: &Side, draft: &Draft, lines: &mut Lines) {
    let l = v.l;
    let Some(Answer {
        view,
        pins: settings,
        ..
    }) = read(v)
    else {
        return lines.push(v.pending(T::ModelsFailed));
    };
    let role = |name: &str| view.roles.iter().find(|r| r.role == name);
    let maker = role("build").and_then(|r| r.models.first());
    for r in &view.roles {
        // The judge is another company's model where there is one (§8.4).
        let other = |m: &&ModelInfo| maker.is_none_or(|made| made.vendor != m.vendor);
        let first = match r.role.as_str() {
            "verify" => r.models.iter().find(other).or(r.models.first()),
            _ => r.models.first(),
        };
        let (text, color) = match first {
            Some(m) => (model(l, m), TEXT),
            None => {
                let why = r.skipped.iter().map(|s| notice(l, &s.reason)).next();
                let none = T::NoModelNow.text(l);
                (
                    why.map_or(none.into(), |why| format!("{none} · {why}")),
                    RED,
                )
            }
        };
        let name = span(format!("  {}  ", role_name(l, &r.role)), MUTED);
        lines.push(Line::from(vec![name, span(text, color)]));
        if r.role == "verify"
            && first
                .zip(maker)
                .is_some_and(|(m, made)| m.vendor == made.vendor)
        {
            lines.push(Line::from(span(
                format!("  ⚠ {}", T::SameCompany.text(l)),
                GOLD,
            )));
        }
    }
    let pins = draft.iter().flat_map(|models| &models.role_pins);
    for (name, id) in pins {
        if role(name).is_some_and(|r| r.active.first().is_some_and(|now| now != id)) {
            let text = format!("  ↺ {} · {}", role_name(l, name), T::PinLetGo.text(l));
            lines.push(Line::from(span(text, GOLD)));
        }
    }
    let of = |(name, id): &(&String, &String)| role(name).map(|r| pinned(draft, r, id));
    for (name, id) in &settings {
        if of(&(name, id)) == Some(Pinned::LetGo) {
            let text = T::SettingsPinLetGo.text(l);
            let text = format!("  ↺ {} · {text} · {}", role_name(l, name), plain(id));
            lines.push(Line::from(span(text, GOLD)));
        }
    }
    let kept = settings.iter().filter(|pin| of(pin) == Some(Pinned::Kept));
    match kept.count() {
        0 => {}
        n => {
            let text = T::SettingsPinsKept.fill(l, &[("n", &n.to_string())]);
            lines.push(Line::from(span(format!("  {text}"), MUTED)));
        }
    }
}

/// Why this route cannot be picked for the role now.
fn not_now<'a>(s: &'a Snapshot, role: &str, id: &str) -> Option<&'a MessageRef> {
    let role = s.orchestration.roles.iter().find(|r| r.role == role)?;
    let skip = role.skipped.iter().find(|s| s.offering_id == id)?;
    Some(&skip.reason)
}

pub(super) fn goal_sheet(v: &Side, goal: &str, draft: &Draft, seen: &Seen) -> Sheet {
    let (l, s) = (v.l, v.s);
    let title = |text: T| Line::from(span(text.text(l), GEMINI));
    let mut lines = vec![title(match draft {
        None => T::ModelsNow,
        Some(_) => T::ModelsThen,
    })];
    outcome(v, draft, &mut lines);
    let n = cards_left(s, goal).to_string();
    let after = T::ModelsAfter.fill(l, &[("n", &n)]);
    lines.push(Line::from(span(format!("  {after}"), MUTED)));

    let models = draft.clone().unwrap_or_else(plainly);
    let (mut focus, mut part) = (None, None);
    for (i, choice) in choices(s, &companies(v, seen)).iter().enumerate() {
        let (of, name, what) = match choice {
            Choice::Preset(preset) => {
                let (name, what) = match preset {
                    ModelPreset::Fast => (T::PresetFast, T::PresetFastWhat),
                    ModelPreset::Best => (T::PresetBest, T::PresetBestWhat),
                    ModelPreset::SaveLimit => (T::PresetSave, T::PresetSaveWhat),
                    _ => (T::PresetBalanced, T::PresetBalancedWhat),
                };
                let text = format!("{} · {}", name.text(l), what.text(l));
                (T::ModelsPreset.text(l).to_owned(), text, "")
            }
            Choice::Vendor(id) => {
                let mut name = vendor(l, id);
                if no_route(s, id) {
                    let why = match reasons(l, s, id) {
                        // Without the company nobody can tell which reason is its own.
                        none if none.is_empty() => word(l, MessageKey::OnboardCheckNoRoute),
                        all => all.join(" · "),
                    };
                    name = format!("{name} · {why}");
                }
                (T::ModelsVendors.text(l).into(), name, "")
            }
            Choice::Pin(role, id) => {
                let known = known(s);
                let info = known.iter().find(|(i, _)| Some(*i) == id.as_ref());
                let name = match (id, info) {
                    (None, _) => T::ModelsAuto.text(l).to_owned(),
                    (Some(id), Some((_, m))) => format!("{} · {}", model(l, m), plain(id)),
                    (Some(id), None) => match not_now(s, role, id) {
                        Some(why) => format!("{} · {}", plain(id), notice(l, why)),
                        None => plain(id),
                    },
                };
                let of = format!("{} · {}", T::ModelsPins.text(l), role_name(l, role));
                (of, name, "📌 ")
            }
        };
        if part.as_ref() != Some(&of) {
            lines.push(Line::default());
            lines.push(Line::from(span(of.clone(), GEMINI)));
            part = Some(of);
        }
        let on = choice.on(&models);
        let dot = match (choice, on) {
            (Choice::Vendor(_), true) => "[x]",
            (Choice::Vendor(_), false) => "[ ]",
            (_, true) => "●",
            _ => "○",
        };
        let pin = if on && !matches!(choice, Choice::Pin(_, None)) {
            what
        } else {
            ""
        };
        let picked = i == v.row;
        if picked {
            focus = Some((lines.len(), lines.len() + 1));
        }
        let mark = if picked { "▸" } else { " " };
        lines.push(Line::from(span(
            format!("{mark} {dot} {pin}{name}"),
            if picked { WHITE } else { TEXT },
        )));
    }
    lines.push(Line::default());
    lines.push(Line::from(span(T::ModelsNoKeys.text(l), MUTED)));
    Sheet {
        head: format!("{} · {}", T::GoalModels.text(l), plain(goal)),
        about: T::GoalModelsAbout.text(l).into(),
        note: None,
        keys: T::KeysGoalModels,
        lines,
        focus,
    }
}

/// Whether this turns off the only company of the page that is on. The engine takes no such choice.
fn last_company(all: &[Choice], draft: &Draft, choice: &Choice) -> bool {
    let models = draft.clone().unwrap_or_else(plainly);
    let on = |c: &Choice| matches!(c, Choice::Vendor(_)) && c.on(&models);
    on(choice) && !all.iter().any(|c| c != choice && on(c))
}

pub(super) fn goal_key(v: &Side, goal: &str, draft: &Draft, seen: &Seen, code: KeyCode) -> Move {
    let companies = companies(v, seen);
    let all = choices(v.s, &companies);
    match (code, all.get(v.row), draft) {
        (KeyCode::Char(' '), Some(_), _) if !v.row_shown => Move::Step(Step::ShowRow),
        // The reason stands beside the route.
        (KeyCode::Char(' '), Some(Choice::Pin(role, Some(id))), _)
            if not_now(v.s, role, id).is_some() =>
        {
            Move::Step(Step::Tell(T::ModelNotNow))
        }
        (KeyCode::Char(' '), Some(choice), _) if last_company(&all, draft, choice) => {
            Move::Step(Step::Tell(T::ModelsLastCompany))
        }
        (KeyCode::Char(' '), Some(choice), _) => {
            let mut models = draft.clone().unwrap_or_else(plainly);
            let mut routes = seen.routes.clone();
            let known = known(v.s).into_iter();
            routes.extend(known.map(|(id, m)| (id.clone(), m.vendor.clone())));
            choice.take(&routes, &mut models);
            let seen = Seen { companies, routes };
            Move::Change(Page::GoalModels(goal.to_owned(), Some(models), seen))
        }
        (KeyCode::Enter, _, None) => Move::Step(Step::Tell(T::ModelsUnchanged)),
        // Nothing goes out before the page shows what it comes to.
        (KeyCode::Enter, _, Some(_)) if read(v).is_none() => {
            let lost = v.failed || v.found.is_some();
            Move::Step(Step::Tell(if lost { T::ModelsFailed } else { T::Loading }))
        }
        (KeyCode::Enter, _, Some(models)) => {
            let params = P::GoalSetModels {
                goal_id: goal.to_owned(),
                r#override: models.clone(),
            };
            Move::Step(Step::Send(Box::new(Request::about(goal, params))))
        }
        _ => reload(v, code),
    }
}

/// Whether models can be chosen for the goal now.
pub(super) fn open(phase: GoalPhase) -> bool {
    use GoalPhase::{Blueprint, Launching, Planning, PrepFailed, Preparing, Running};
    matches!(
        phase,
        Blueprint | Preparing | PrepFailed | Planning | Launching | Running
    )
}
