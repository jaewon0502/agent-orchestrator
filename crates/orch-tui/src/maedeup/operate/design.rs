//! Screen 1 (DESIGN.md §25.2): the design a person approves. Three lines sum it up. Below them
//! what is hard to undo comes first, and what the newest version changed is marked. `s` opens and
//! closes the rest.
use super::{
    Operate, P, T,
    draw::{block, labelled, list, one_line, one_ways, violations},
    estimate,
};
use crate::maedeup::{
    mapping::{check, notice, plain, playbook, proof_kind},
    theme::*,
};
use crossterm::event::KeyCode;
use orch_contract::{
    ApprovalMode, ArtifactForm, Blueprint, FieldOrigin, GoalPhase as Phase, GuardrailKind,
    GuardrailSpec, LandingPlan, LandingTarget, LimitPreset, Locale, Phase0Session, Scalar,
    Snapshot,
};
use ratatui::{style::Color, text::Line};
use std::{collections::HashMap, time::Instant};

/// What the screen has seen of a goal before it starts.
struct Seen {
    phase: Phase,
    /// The engine's time when the goal entered this phase.
    since: f64,
    /// It stands still with a failure. What comes after that starts anew.
    failed: bool,
    design: Option<Blueprint>,
    /// The version that `design` replaced.
    before: Option<Blueprint>,
}

#[derive(Default)]
pub(super) struct History(HashMap<String, Seen>);

impl History {
    pub fn follow(&mut self, s: &Snapshot) {
        self.0
            .retain(|goal, _| s.phase0.iter().any(|p| p.goal_id == *goal));
        for p in &s.phase0 {
            let seen = self.0.entry(p.goal_id.clone()).or_insert_with(|| {
                // The change into this phase was not seen. It is the last the goal came to.
                let goal = s.goals.iter().find(|g| g.goal_id == p.goal_id);
                Seen {
                    phase: p.phase,
                    since: goal.map_or(s.at, |g| g.updated_at.min(s.at)),
                    failed: false,
                    design: None,
                    before: None,
                }
            });
            let failed = p.failure.is_some();
            if seen.phase != p.phase || (seen.failed && !failed) {
                (seen.phase, seen.since) = (p.phase, s.at);
            }
            seen.failed = failed;
            if let Some(bp) = &p.blueprint
                && seen.design.as_ref().map(|old| old.version) != Some(bp.version)
            {
                seen.before = seen.design.replace(bp.clone());
            }
        }
    }

    /// The engine's time when this goal began what it is at.
    pub fn since(&self, goal: &str) -> Option<f64> {
        Some(self.0.get(goal)?.since)
    }

    fn before(&self, bp: &Blueprint) -> Option<&Blueprint> {
        self.0.get(&bp.goal_id)?.before.as_ref()
    }
}

/// One value of the design.
struct Fact {
    title: T,
    value: String,
    origin: Option<FieldOrigin>,
    /// Expensive to change once code stands on it (`U57`).
    hard: bool,
    changed: bool,
}

/// The part of a page that `s` opens and closes. Nothing that the person has to decide about is
/// in it.
pub(super) struct Fold<'a> {
    pub out: &'a mut Vec<Line<'static>>,
    pub open: bool,
    pub hidden: usize,
}

impl Fold<'_> {
    /// `stays`: the line is always in view.
    pub fn push(&mut self, stays: bool, line: impl Into<Line<'static>>) {
        if stays || self.open {
            self.out.push(line.into());
        } else {
            self.hidden += 1;
        }
    }

    /// What `s` does now. The closed commands that this computer will run are counted.
    pub fn end(self, l: Locale, commands: usize) {
        let mut text = match (self.open, self.hidden) {
            (true, _) => T::BriefLess.text(l).to_owned(),
            (false, 0) => return,
            (false, n) => T::BriefMore.fill(l, &[("n", &n.to_string())]),
        };
        if commands > 0 && !self.open {
            let commands = T::BriefCommands.fill(l, &[("n", &commands.to_string())]);
            text = format!("{text} · {commands}");
        }
        self.out.push(Line::from(span(text, GOLD)));
    }
}

/// What, where and within which limits, in three lines (§25.2, §25.4).
pub(super) fn brief(
    l: Locale,
    what: String,
    scope: String,
    (limits, color): (String, Color),
    out: &mut Vec<Line<'static>>,
) {
    for (title, text, color) in [
        (T::BriefWhat, what, WHITE),
        (T::BriefScope, scope, WHITE),
        (T::BriefLimits, limits, color),
    ] {
        let title = span(format!("{}  ", title.text(l)), MUTED);
        out.push(Line::from(vec![title, span(text, color)]));
    }
}

/// The parts of the project that a design touches. One without parts names its first milestone.
pub(super) fn scope(l: Locale, bp: &Blueprint) -> String {
    let work = &bp.contracts.work;
    let first = work.milestones.first();
    let first = first.map_or_else(|| T::NotGiven.text(l).into(), |m| labelled(l, &m.goal));
    list(work.zones.iter().map(|z| labelled(l, &z.name)), &first)
}

/// The person's own share of the limits, and the time set for the goal.
fn reserve(l: Locale, bp: &Blueprint) -> String {
    let limits = &bp.contracts.work.limits;
    let share = format!("{}%", limits.human_reserve_pct);
    match limits.time_box_min {
        Some(minutes) => format!("{share} · {} {minutes}", T::TimeBox.text(l)),
        None => share,
    }
}

/// The values of a design, next to the version it replaced.
struct Facts<'a> {
    bp: &'a Blueprint,
    before: Option<&'a Blueprint>,
    rows: Vec<Fact>,
}

impl<'a> Facts<'a> {
    /// `part` is what the value was read from, so a change that the text leaves out counts too.
    fn add<V: PartialEq>(
        &mut self,
        title: T,
        field: &str,
        part: impl Fn(&'a Blueprint) -> V,
        value: String,
    ) {
        // A value can be recorded for the field or for a part of it.
        let origin = self.bp.field_origins.iter().find(|(path, _)| {
            path.strip_prefix(field)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(['.', '[']))
        });
        self.rows.push(Fact {
            title,
            value,
            origin: origin.map(|(_, origin)| *origin),
            hard: false,
            changed: self.before.is_some_and(|old| part(old) != part(self.bp)),
        });
    }

    /// The person's own answer needs no warning, and there is nothing to undo in an empty list.
    fn hard_to_undo(&mut self, chosen: bool) {
        if let Some(fact) = self.rows.last_mut() {
            fact.hard = chosen && fact.origin != Some(FieldOrigin::Human);
        }
    }
}

fn form(l: Locale, bp: &Blueprint) -> String {
    let name = match bp.form {
        ArtifactForm::WebApp => T::FormWeb.text(l),
        ArtifactForm::Cli => T::FormCli.text(l),
        ArtifactForm::Bot => T::FormBot.text(l),
        ArtifactForm::Library => T::FormLibrary.text(l),
        ArtifactForm::MlPipeline => T::FormMl.text(l),
        ArtifactForm::DataAnalysis => T::FormData.text(l),
        ArtifactForm::Game => T::FormGame.text(l),
        ArtifactForm::Other => T::FormOther.text(l),
        _ => bp.form.as_str(),
    };
    match &bp.form_label {
        Some(label) => format!("{name} · {}", labelled(l, label)),
        None => name.to_owned(),
    }
}

fn landing(l: Locale, target: LandingTarget) -> &'static str {
    match target {
        LandingTarget::Branch => T::LandBranch.text(l),
        LandingTarget::DraftPr => T::LandDraft.text(l),
        LandingTarget::Main => T::LandMain.text(l),
        _ => target.as_str(),
    }
}

/// What the remote means for the landing: that everyone could read a draft PR there, or why none
/// can be chosen (§25.2).
fn about_remote(l: Locale, landing: &LandingPlan) -> String {
    let remote = landing.remote.as_deref().map(plain).unwrap_or_default();
    let values = [("remote", remote.as_str())];
    let text = match (landing.target, landing.remote_public) {
        (LandingTarget::DraftPr, Some(false)) => return String::new(),
        (LandingTarget::DraftPr, _) => T::PublicRemote.fill(l, &values),
        _ if landing.available.contains(&LandingTarget::DraftPr) => return String::new(),
        _ if landing.remote.is_none() => T::NoDraftRemote.text(l).to_owned(),
        (_, None) => T::NoDraftGh.fill(l, &values),
        _ => T::NoDraftOther.text(l).to_owned(),
    };
    format!(" · {text}")
}

fn facts<'a>(l: Locale, bp: &'a Blueprint, before: Option<&'a Blueprint>) -> Vec<Fact> {
    let none = T::None.text(l);
    let mut f = Facts {
        bp,
        before,
        rows: Vec::new(),
    };
    // Of the choices that are hard to undo a design records the language and the packages that
    // the code is built on. They come first (§25.2).
    let env = &bp.contracts.environment;
    let tools = env.toolchains.iter().map(|t| {
        let version = t.version.as_deref().unwrap_or("");
        format!("{} {version} · {}", t.lang, t.manager)
    });
    f.add(
        T::Toolchain,
        "contracts.environment.toolchains",
        |b| &b.contracts.environment.toolchains,
        list(tools, none),
    );
    f.hard_to_undo(!env.toolchains.is_empty());
    let packages = env.packages.iter().map(|p| p.name.clone());
    f.add(
        T::Packages,
        "contracts.environment.packages",
        |b| &b.contracts.environment.packages,
        list(packages, none),
    );
    // The tools of the guardrails can go again without a trace in the code.
    let tool = |name: &str| bp.guardrails.iter().any(|g| g.tool == name);
    f.hard_to_undo(env.packages.iter().any(|p| !tool(&p.name)));
    f.add(T::Form, "form", |b| (b.form, &b.form_label), form(l, bp));
    let kind = playbook(l, bp.playbook);
    f.add(
        T::Playbook,
        "playbook",
        |b| b.playbook,
        format!("{kind} · {}", notice(l, &bp.playbook_reason)),
    );
    if let Some(playbook) = f.rows.last_mut().filter(|_| bp.playbook_auto) {
        playbook.origin = Some(FieldOrigin::AiAuto);
    }
    let work = &bp.contracts.work;
    f.add(
        T::Landing,
        "contracts.work.landing.target",
        |b| &b.contracts.work.landing,
        format!(
            "{} · {}{}",
            landing(l, work.landing.target),
            plain(&work.landing.branch),
            about_remote(l, &work.landing)
        ),
    );
    f.add(
        T::Reserve,
        "contracts.work.limits.preset",
        |b| &b.contracts.work.limits,
        reserve(l, bp),
    );
    let spec = &bp.contracts.verification;
    let mut checks: Vec<String> = Vec::new();
    for id in spec.m1_checks.iter().chain(&spec.full_test) {
        let name = check(l, id);
        if !checks.contains(&name) {
            checks.push(name);
        }
    }
    f.add(
        T::Checks,
        "contracts.verification.checks",
        |b| {
            let spec = &b.contracts.verification;
            (&spec.checks, &spec.m1_checks, &spec.full_test)
        },
        format!("{} · {}", spec.checks.len(), list(checks, none)),
    );
    let mut proofs: Vec<String> = Vec::new();
    for proof in &spec.proofs {
        let name = proof_kind(l, proof.kind);
        if !proofs.contains(&name) {
            proofs.push(name);
        }
    }
    f.add(
        T::Proofs,
        "contracts.verification.proofs",
        |b| &b.contracts.verification.proofs,
        list(proofs, none),
    );
    if !bp.states.is_empty() {
        f.add(
            T::States,
            "states",
            |b| &b.states,
            list(bp.states.iter().cloned(), none),
        );
        let moves = bp.transitions.iter().map(|t| {
            let must = if t.required { "*" } else { "" };
            format!("{}→{}{must}", t.src, t.dst)
        });
        f.add(
            T::Transitions,
            "transitions",
            |b| &b.transitions,
            list(moves, none),
        );
    }
    let rules = bp.guardrails.iter().filter(|g| g.enabled || found(g));
    f.add(
        T::Guardrails,
        "guardrails",
        |b| &b.guardrails,
        list(rules.map(|g| rule(l, bp, g)), none),
    );
    f.add(
        T::Skills,
        "applied_skills",
        |b| &b.applied_skills,
        list(bp.applied_skills.iter().cloned(), none),
    );
    let zones = work
        .zones
        .iter()
        .map(|z| format!("{} ({})", labelled(l, &z.name), z.owns_paths.join(" ")));
    f.add(
        T::Zones,
        "contracts.work.zones",
        |b| &b.contracts.work.zones,
        list(zones, none),
    );
    if let Some(arena) = &bp.arena {
        let (a, b) = &arena.options;
        let text = format!(
            "{} · {} / {}",
            labelled(l, &arena.question),
            labelled(l, a),
            labelled(l, b)
        );
        f.add(T::Arena, "arena", |b| &b.arena, text);
    }
    f.rows
}

/// Whether the repository had this rule before orch, which only the repository itself changes.
fn found(g: &GuardrailSpec) -> bool {
    g.origin == "detected"
}

/// What one guardrail holds to, in plain words, and with which tool.
fn rule(l: Locale, bp: &Blueprint, g: &GuardrailSpec) -> String {
    let what = match (g.rule_id.as_str(), g.kind) {
        ("py.ruff.pyflakes", _) => T::RuleNames,
        ("py.ruff.bugbear", _) => T::RuleTraps,
        ("py.ruff.forbid_debug", _) => T::RuleDebug,
        ("py.ruff.lint", _) if !found(g) => T::RuleLeftovers,
        (_, GuardrailKind::Typecheck) => T::RuleTypes,
        (_, GuardrailKind::ImportBoundary) => T::RuleLayers,
        (_, GuardrailKind::Unused) => T::RuleUnused,
        _ => T::RuleLint,
    };
    let mut text = format!("{} ({})", what.text(l), g.tool);
    if g.kind == GuardrailKind::ImportBoundary && !bp.layers.is_empty() {
        text = format!("{text} · {}", bp.layers.join(" → "));
    }
    if let Some(until) = g.warn_until {
        let until = T::RuleWarns.fill(l, &[("milestone", until.as_str())]);
        text = format!("{text} · {until}");
    }
    if found(g) && !g.enabled {
        text = format!("{text} · {}", T::RuleNotRun.text(l));
    }
    text
}

/// The one after `now`, from the start again at the end.
fn next<V: PartialEq>(all: impl IntoIterator<Item = V>, now: &V) -> Option<V> {
    let mut all: Vec<_> = all.into_iter().collect();
    let at = all.iter().position(|v| v == now).map_or(0, |i| i + 1);
    (!all.is_empty()).then(|| all.swap_remove(at % all.len()))
}

impl Operate {
    /// What the engine is making, and how long it has been at it.
    pub(super) fn waiting(&self, l: Locale, s: &Phase0Session, what: T) -> Line<'static> {
        let mut text = what.text(l).to_owned();
        let run = s.running.as_ref();
        let since = run.map(|run| run.started_at);
        if let Some(since) = since.or_else(|| self.history.since(&s.goal_id)) {
            let passed = self.engine_now(Instant::now()) - since;
            let left = run.and_then(|run| estimate::rest(l, run.eta.as_ref()?, passed));
            text = format!(
                "{text} {} {} · {}",
                T::Elapsed.text(l),
                estimate::clock(passed),
                left.as_deref().unwrap_or(T::LeftUnknown.text(l))
            );
        }
        Line::from(span(text, GOLD))
    }

    /// The keys that change one value of the design. The engine answers with a new version.
    pub(super) fn design_key(&mut self, key: char, now: Instant) {
        match key {
            'v' => return self.open_design(now),
            'm' => return self.other_mode(now),
            _ => {}
        }
        let shown = self.session().and_then(|s| s.blueprint.as_ref());
        let Some(bp) = shown.filter(|b| b.confirmed.is_none()) else {
            return;
        };
        let work = &bp.contracts.work;
        let (field, value) = match key {
            'b' => {
                let landing = &work.landing;
                let offered = LandingTarget::ALL.into_iter();
                let offered = offered.filter(|t| landing.available.contains(t));
                match next(offered, &landing.target).filter(|t| *t != landing.target) {
                    Some(target) => ("landing.target", target.as_str()),
                    None => return self.tell(T::OneLanding),
                }
            }
            _ => match next(LimitPreset::ALL, &work.limits.preset) {
                Some(preset) => ("limits.preset", preset.as_str()),
                None => return,
            },
        };
        let params = P::BlueprintSet {
            field: field.into(),
            value: Scalar::Str(value.into()),
        };
        let displayed = self.displayed();
        if self.ready(now) {
            self.send(params, displayed, false, now);
        }
    }

    /// The design on the page while it can still change.
    fn still_open(&self) -> Option<&Blueprint> {
        let shown = self.session()?.blueprint.as_ref();
        shown.filter(|b| b.confirmed.is_none())
    }

    pub(super) fn has_rule(&self, id: &str) -> bool {
        self.still_open()
            .is_some_and(|b| b.guardrails.iter().any(|g| g.rule_id == id))
    }

    pub(super) fn open_rules(&mut self, now: Instant) {
        let Some(bp) = self.still_open() else {
            return;
        };
        let Some(first) = bp.guardrails.first().map(|g| g.rule_id.clone()) else {
            return self.tell(T::NoRules);
        };
        if self.ready(now) {
            self.rules = Some(first);
            self.notice = None;
            self.repaint(now);
        }
    }

    /// Space turns the rule `id` off or on. The engine answers with a new version of the design.
    pub(super) fn rule_key(&mut self, code: KeyCode, id: &str, now: Instant) {
        let rules = self.still_open().map_or(&[][..], |b| &b.guardrails);
        let Some(at) = rules.iter().position(|g| g.rule_id == id) else {
            self.rules = None;
            return;
        };
        let name = |at: usize| rules.get(at).map(|g| g.rule_id.clone());
        match code {
            KeyCode::Up => self.rules = name(at.saturating_sub(1)),
            KeyCode::Down => self.rules = name((at + 1).min(rules.len() - 1)),
            KeyCode::Char(' ') => {
                let g = &rules[at];
                if found(g) {
                    return self.tell(T::RulesOfRepository);
                }
                let params = P::BlueprintSet {
                    field: format!("guardrails.{}.enabled", g.rule_id),
                    value: Scalar::Bool(!g.enabled),
                };
                let displayed = self.displayed();
                if self.ready(now) {
                    self.send(params, displayed, false, now);
                }
            }
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('r') => self.rules = None,
            _ => return,
        }
        self.repaint(now);
    }

    pub(super) fn rule_lines(&self, l: Locale, id: &str) -> Vec<Line<'static>> {
        let mut lines = vec![Line::from(span(T::RulesTitle.text(l), WHITE))];
        let Some(bp) = self.still_open() else {
            return lines;
        };
        if bp.guardrails.iter().any(found) {
            lines.push(Line::from(span(T::RulesOfRepository.text(l), MUTED)));
        }
        for g in &bp.guardrails {
            let mark = if g.rule_id == id { "›" } else { " " };
            let (dot, color) = if g.enabled {
                ("●", GOLD)
            } else {
                ("○", TEXT)
            };
            let text = format!("{mark} {dot} {}", rule(l, bp, g));
            lines.push(Line::from(span(text, color)));
        }
        lines
    }

    /// Ask for the other approval mode of this goal (§24.3). The engine asks back what that means,
    /// and the page says the new mode only with the engine's news.
    fn other_mode(&mut self, now: Instant) {
        let Some(s) = self.session() else { return };
        if self.design_failed(s) {
            return self.tell(T::DesignFailed);
        }
        if s.blueprint.as_ref().is_none_or(|b| b.confirmed.is_some()) {
            return;
        }
        let mode = match s.approval_mode {
            ApprovalMode::Auto => ApprovalMode::ReviewImportant,
            _ => ApprovalMode::Auto,
        };
        let goal_id = s.goal_id.clone();
        let displayed = self.displayed();
        if self.ready(now) {
            let params = P::GoalSetApprovalMode { goal_id, mode };
            self.send(params, displayed, false, now);
        }
    }

    pub(super) fn draw_design(&self, l: Locale, bp: &Blueprint, out: &mut Vec<Line<'static>>) {
        let before = self.history.before(bp);
        let rows = facts(l, bp, before);
        let work = &bp.contracts.work;
        let old = before.map(|b| (&b.summary, &b.contracts.work.milestones));
        let new_part = |known: Option<bool>| if known == Some(false) { "● " } else { "" };
        let limits = self.snapshot().map_or(&[][..], |s| &s.limits);
        let limits = estimate::limits(l, limits);
        let mut eta = estimate::duration(l, &bp.eta);
        if bp.eta.provisional {
            eta = format!("{eta} · {}", T::Provisional.text(l));
        }
        let kind = playbook(l, bp.playbook);
        let what = format!("{kind} · {}", labelled(l, &bp.summary.headline));
        let own = format!("{} {}", T::Reserve.text(l), reserve(l, bp));
        let own = (format!("{own} · {limits}"), WHITE);
        brief(l, what, scope(l, bp), own, out);
        out.push(Line::default());
        violations(l, &bp.violations, out);
        if self.hand.keeps(&bp.goal_id) {
            out.push(Line::from(span(T::HandKept.text(l), GOLD)));
        }

        let mut fold = Fold {
            out,
            open: self.details,
            hidden: 0,
        };
        let say = |title: String, text: String, color| {
            Line::from(vec![span(format!("{title}  "), MUTED), span(text, color)])
        };

        let decided = bp.field_origins.values();
        let decided = decided.filter(|o| !matches!(o, FieldOrigin::Human)).count();
        let hard = rows.iter().filter(|f| f.hard).count();
        let mut count = decided.to_string();
        if hard > 0 {
            count = format!("{count} · {} {hard}", T::HardToUndo.text(l));
        }
        fold.push(true, say(T::AiCount.text(l).into(), count, TEXT));
        if let Some(before) = before {
            let changed = rows.iter().filter(|f| f.changed).count();
            let title = T::ChangedParts.text(l);
            let text = format!("v{} → v{} · {changed}", before.version, bp.version);
            fold.push(true, say(format!("● {title}"), text, GOLD));
        }
        one_ways(l, bp.one_way.as_deref(), fold.out);
        let goals = self.snapshot().into_iter().flat_map(|s| &s.goals);
        if let Some(goal) = goals.into_iter().find(|g| g.goal_id == bp.goal_id) {
            let share = goal.verify_share.target * 100.0;
            let text = format!("{} {share:.0}%", T::ShareTarget.text(l));
            fold.push(false, say(T::VerifyShare.text(l).into(), text, TEXT));
        }
        fold.push(false, say(T::Estimate.text(l).into(), eta, TEXT));
        fold.push(false, say(T::LimitLine.text(l).into(), limits, TEXT));
        for f in rows {
            let mark = if f.changed { "● " } else { "" };
            let color = if f.changed { GOLD } else { TEXT };
            let mut spans = vec![
                span(format!("{mark}{}  ", f.title.text(l)), MUTED),
                span(f.value, color),
            ];
            let from = match f.origin {
                Some(FieldOrigin::Human) => T::OriginHuman.text(l),
                Some(FieldOrigin::AiDecided) => T::OriginDecided.text(l),
                Some(FieldOrigin::AiAuto) => T::OriginAuto.text(l),
                _ => "",
            };
            if !from.is_empty() {
                spans.push(span(format!("  ({from})"), CODEX));
            }
            if f.hard {
                spans.push(span(format!("  {}", T::HardToUndo.text(l)), RED));
            }
            // A comparison of two ways is a question that is still open, and a push that
            // everyone can read is an external action.
            let landing = &work.landing;
            let publishes = f.title == T::Landing
                && landing.target == LandingTarget::DraftPr
                && landing.remote_public != Some(false);
            let open = publishes || f.title == T::Arena;
            fold.push(f.hard || f.changed || open, spans);
        }

        fold.push(false, "");
        let headline = labelled(l, &bp.summary.headline);
        fold.push(false, span(headline, WHITE));
        for section in &bp.summary.sections {
            let mark = new_part(old.map(|(summary, _)| summary.sections.contains(section)));
            let title = format!("{mark}{}", labelled(l, &section.title));
            fold.push(!mark.is_empty(), span(title, GEMINI));
            let mut body = Vec::new();
            block(l, &section.body, &mut body);
            body.into_iter()
                .for_each(|line| fold.push(!mark.is_empty(), line));
        }
        let mut commands = 0;
        let proofs = &bp.contracts.verification.proofs;
        let old_proofs = before.map(|b| &b.contracts.verification.proofs);
        for m in &work.milestones {
            let steps = m.proofs.iter();
            let steps = steps.filter_map(|id| proofs.iter().find(|p| p.proof_id == *id));
            let steps: Vec<_> = steps
                .map(|p| (p, new_part(old_proofs.map(|old| old.contains(p)))))
                .collect();
            let mark = new_part(old.map(|(_, milestones)| milestones.contains(m)));
            let goal = vec![
                span(format!("{mark}{}  ", m.milestone.as_str()), GEMINI),
                span(labelled(l, &m.goal), TEXT),
            ];
            let stays = !mark.is_empty() || steps.iter().any(|(_, mark)| !mark.is_empty());
            fold.push(stays, goal);
            // The program runs these on this computer, so what a person confirms is the command.
            for (p, mark) in steps {
                let mut text = format!("    {mark}{}", proof_kind(l, p.kind));
                let command = p.command.as_ref().map(|c| &c.display);
                commands += usize::from(command.is_some() && mark.is_empty());
                for part in [command, p.stdin.as_ref()].into_iter().flatten() {
                    text.push_str(" · ");
                    text.push_str(&one_line(part));
                }
                let color = if mark.is_empty() { MUTED } else { GOLD };
                fold.push(!mark.is_empty(), span(text, color));
            }
        }
        fold.end(l, commands);
    }
}
