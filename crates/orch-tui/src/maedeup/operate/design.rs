//! Screen 1 (DESIGN.md §25.2): the design a person approves. Three lines sum it up. Below them
//! what is hard to undo comes first, and what the newest version changed is marked. `s` opens and
//! closes the rest.
use super::{
    Operate, P, T,
    draw::{block, folders, in_folder, labelled, list, one_line, one_ways, violations},
    estimate,
};
use crate::maedeup::{
    mapping::{check, notice, plain, playbook, proof_kind},
    theme::*,
};
use orch_contract::{
    ApprovalMode, ArtifactForm, Blueprint, Check, CheckScope, FieldOrigin, GoalPhase as Phase,
    JUnitCheck, LandingTarget, LimitPreset, Locale, Phase0Session, Scalar, Snapshot, SuiteLeftOut,
    TOP_FOLDER, VerificationSpec,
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

/// The checks that run tests. Only these can be in a folder.
fn tests(spec: &VerificationSpec) -> impl Iterator<Item = &JUnitCheck> {
    spec.checks.iter().filter_map(|c| match c {
        Check::JUnitCheck(c) => Some(c),
        _ => None,
    })
}

/// The full tests of the repository, one for each part of it.
fn suites(spec: &VerificationSpec) -> impl Iterator<Item = &JUnitCheck> {
    tests(spec).filter(|c| c.scope == CheckScope::Full)
}

/// Those the person took out (§27.8): they are still among the checks, and nothing runs them.
fn taken_out(spec: &VerificationSpec) -> impl Iterator<Item = &JUnitCheck> {
    suites(spec).filter(|c| !spec.full_test.contains(&c.check_id))
}

/// A command as one line. An argument with a space in it has to read as one.
fn typed(argv: &[String]) -> String {
    let whole = |arg: &String| !arg.is_empty() && !arg.contains(char::is_whitespace);
    let args = argv.iter().map(|arg| match whole(arg) {
        true => arg.clone(),
        false => format!("'{arg}'"),
    });
    args.collect::<Vec<_>>().join(" ")
}

/// How many full tests the person took out, and which.
fn off(l: Locale, spec: &VerificationSpec) -> Option<String> {
    let names: Vec<_> = taken_out(spec)
        .map(|c| in_folder(&c.runner, &c.cwd))
        .collect();
    let state = T::SuiteTakenOut.text(l);
    (!names.is_empty()).then(|| format!("{state} {} · {}", names.len(), list(names, "")))
}

/// The checks that run, in the words of the page. `out` are the ids of those that do not.
fn running(l: Locale, spec: &VerificationSpec, out: &[&str]) -> Vec<String> {
    let runs = |id: &str| !out.contains(&id);
    let mut names: Vec<String> = Vec::new();
    let mut add = |name| {
        if !names.contains(&name) {
            names.push(name);
        }
    };
    let ids = spec.m1_checks.iter().chain(&spec.full_test);
    for id in ids.filter(|id| runs(id)) {
        let part = tests(spec).find(|c| c.check_id == *id && c.cwd != TOP_FOLDER);
        add(part.map_or_else(|| check(l, id), |c| in_folder(&c.runner, &c.cwd)));
    }
    // Every folder is named, also that of a check which neither list has.
    let off_ids: Vec<_> = taken_out(spec).map(|c| &c.check_id).collect();
    for c in tests(spec).filter(|c| c.cwd != TOP_FOLDER && !off_ids.contains(&&c.check_id)) {
        if runs(&c.check_id) {
            add(in_folder(&c.runner, &c.cwd));
        }
    }
    names
}

/// What a plan runs once it starts, if a check of it runs in a folder: Auto may have confirmed
/// the design, so nobody has read it yet (§25.4). `left` are the suites that cannot run.
pub(super) fn runs_in_folders(
    l: Locale,
    bp: &Blueprint,
    left: &[SuiteLeftOut],
) -> Option<Line<'static>> {
    let spec = &bp.contracts.verification;
    let mut out: Vec<_> = taken_out(spec).map(|c| c.check_id.as_str()).collect();
    out.extend(left.iter().map(|s| s.check_id.as_str()));
    let runs = |c: &&JUnitCheck| !out.contains(&c.check_id.as_str());
    tests(spec).filter(runs).find(|c| c.cwd != TOP_FOLDER)?;
    let count = spec.checks.len() - tests(spec).filter(|c| !runs(c)).count();
    let names = list(running(l, spec, &out), "");
    Some(Line::from(vec![
        span(format!("{}  ", T::Checks.text(l)), MUTED),
        span(format!("{count} · {names}"), WHITE),
    ]))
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
    let packages = env.packages.iter().map(|p| in_folder(&p.name, &p.cwd));
    f.add(
        T::Packages,
        "contracts.environment.packages",
        |b| &b.contracts.environment.packages,
        list(packages, none),
    );
    f.hard_to_undo(!env.packages.is_empty());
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
            "{} · {}",
            landing(l, work.landing.target),
            plain(&work.landing.branch)
        ),
    );
    f.add(
        T::Reserve,
        "contracts.work.limits.preset",
        |b| &b.contracts.work.limits,
        reserve(l, bp),
    );
    let spec = &bp.contracts.verification;
    let count = spec.checks.len() - taken_out(spec).count();
    let mut run = format!("{count} · {}", list(running(l, spec, &[]), none));
    if let Some(off) = off(l, spec) {
        run = format!("{run} · {off}");
    }
    f.add(
        T::Checks,
        "contracts.verification.checks",
        |b| {
            let spec = &b.contracts.verification;
            (&spec.checks, &spec.m1_checks, &spec.full_test)
        },
        run,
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
    let rules = bp.guardrails.iter().filter(|g| g.enabled);
    f.add(
        T::Guardrails,
        "guardrails",
        |b| &b.guardrails,
        list(rules.map(|g| g.rule_id.clone()), none),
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
        // Enter confirms a folded page too, so what is in a folder stays in view (§27.1).
        let spec = &bp.contracts.verification;
        let packages = &bp.contracts.environment.packages;
        let checks_stay = tests(spec).any(|c| c.cwd != TOP_FOLDER);
        let packages_stay = packages.iter().any(|p| p.cwd != TOP_FOLDER);
        if let Some(off) = off(l, spec).filter(|_| !self.details) {
            let mut text = folders(l, taken_out(spec).map(|c| &c.cwd));
            // The row of the checks names them.
            if !checks_stay {
                text = format!("{text} · {off}");
            }
            fold.push(true, say(T::Checks.text(l).into(), text, TEXT));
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
        let mut folders_at = None;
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
            // A comparison of two ways is a question that is still open.
            let in_folders = match f.title {
                T::Checks => checks_stay,
                T::Packages => packages_stay,
                _ => false,
            };
            let at = fold.out.len();
            let stays = f.hard || f.changed || in_folders;
            fold.push(stays || f.title == T::Arena, spans);
            if in_folders {
                let (first, _) = folders_at.unwrap_or((at, at));
                folders_at = Some((first, fold.out.len()));
            }
        }

        self.folders_at.set(folders_at);

        // With parts, the page has to say what runs where. What is off runs nothing.
        let mut commands = 0;
        let parts = checks_stay || taken_out(spec).next().is_some();
        let shown = |c: &&JUnitCheck| c.scope == CheckScope::Full || c.cwd != TOP_FOLDER;
        for c in tests(spec).filter(shown).filter(|_| parts) {
            let same = |old: &Blueprint| tests(&old.contracts.verification).any(|o| o == c);
            let mark = new_part(before.map(same));
            let name = one_line(&in_folder(&c.runner, &c.cwd));
            let mut text = format!("    {mark}{name} · {}", one_line(&typed(&c.argv)));
            if taken_out(spec).any(|off| off == c) {
                text = format!("{text} · {}", T::SuiteTakenOut.text(l));
            } else {
                commands += usize::from(mark.is_empty());
            }
            let color = if mark.is_empty() { MUTED } else { GOLD };
            fold.push(!mark.is_empty(), span(text, color));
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
