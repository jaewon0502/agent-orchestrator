//! Read-only projection of the current contract snapshot. No display string is an action.
use super::{
    Banner, Board, Decision, Goal, Job, Resource,
    facts::{self, Badge, Facts},
    metrics,
    theme::GOLD,
};
use crate::i18n::{self, Part, ScreenText as T};
use orch_contract::{
    ActivityVerb, CardKind, CardRow, CardState, Ecosystem, EngineState, EtaEstimate, GoalPhase,
    GoalRow, Level, LimitRow, Locale, MessageKey, MessageRef, MetricScoring, ModelInfo,
    PackageChange, PlaceRow, PlaybookKind, ProofKind, QuotaKnowledge, RouteSkip, Scalar, Snapshot,
    TargetRef, TextOrigin, TodoItem, TodoKind, ids::Kind,
};
use std::collections::{BTreeMap, HashMap, HashSet};

// §27.2: sanitize again at the screen boundary, including identifiers and model fields.
pub(super) fn plain(value: &str) -> String {
    value.chars().filter(|&c| !unseen(c)).collect()
}

/// A character that a terminal would act on, or that a person could not see.
fn unseen(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'
            | '\u{e0000}'..='\u{e007f}')
}

/// As [`plain`], with a mark where it leaves a character out: a person confirms a command and its
/// input as they are (§25.2).
pub(super) fn marked(value: &str) -> String {
    let mut out = String::new();
    for c in value.chars() {
        match c {
            '\t' => out.push('⇥'),
            c if unseen(c) => out.extend(c.escape_unicode()),
            c => out.push(c),
        }
    }
    out
}

// Expand only catalog placeholders. Untrusted text remains a labelled, single-line
// value even when it contains another placeholder or terminal controls.
pub(super) fn notice(locale: Locale, message: &MessageRef) -> String {
    let message = MessageRef {
        args: worded(locale, &message.args),
        ..message.clone()
    };
    let Some(parts) = i18n::message(locale, &message) else {
        return message.key.as_str().to_owned();
    };
    let mut out = String::new();
    for part in parts {
        match part {
            Part::Literal(literal) => out.push_str(literal),
            Part::Value(value) => out.push_str(&plain(&i18n::format_value(value))),
            Part::Text(text) => {
                out.push('[');
                out.push_str(i18n::source_label(locale, text.origin));
                out.push_str("] ");
                out.push_str(&plain(&text.text));
                if text.truncated {
                    out.push('…');
                }
            }
        }
    }
    out
}

/// The arguments of a message, with words for the checks and the kinds of finding, which the
/// engine names by its own ids (§26.5).
pub(super) fn worded(l: Locale, args: &BTreeMap<String, Scalar>) -> BTreeMap<String, Scalar> {
    let mut args = args.clone();
    for (name, value) in &mut args {
        if let Scalar::Str(id) = value {
            match name.as_str() {
                "check_id" => *id = check(l, id),
                "finding" => *id = finding(l, id),
                _ => {}
            }
        }
    }
    args
}

/// The text of a key without arguments.
pub(super) fn word(l: Locale, key: MessageKey) -> String {
    let message = MessageRef {
        key,
        args: Default::default(),
        text_args: Default::default(),
    };
    notice(l, &message)
}

pub(super) fn playbook(l: Locale, kind: PlaybookKind) -> &'static str {
    match kind {
        PlaybookKind::Feature => T::Feature.text(l),
        PlaybookKind::Prototype => T::Prototype.text(l),
        PlaybookKind::Bugfix => T::Bugfix.text(l),
        PlaybookKind::Hillclimb => T::Hillclimb.text(l),
        PlaybookKind::Gardening => T::Gardening.text(l),
        _ => kind.as_str(),
    }
}

/// The name of a check of a design or a finished goal. Besides the ids that a design gives, the
/// engine names the steps of its own check.
pub(super) fn check(l: Locale, id: &str) -> String {
    let name = match id {
        "nonexec" => T::ChangedFiles,
        "red_check" => T::FailsFirst,
        "acceptance" => T::PinnedTests,
        "full_test" => T::WholeTest,
        "gate_weakening" => T::CheckWeakened,
        "ratchet_regressed" => T::CheckRatchet,
        "lint" => T::CheckLint,
        "unused" => T::CheckUnused,
        "typecheck" => T::CheckTypes,
        "import_boundary" => T::CheckLayers,
        "proof" => T::Proofs,
        "recheck" => T::CheckRecheck,
        "pin" => T::CheckPin,
        _ => return id.to_owned(),
    };
    name.text(l).to_owned()
}

/// What a judge's finding is about.
fn finding(l: Locale, kind: &str) -> String {
    let name = match kind {
        "spec" => T::FindingSpec,
        "edge_case" => T::FindingEdgeCase,
        "regression" => T::FindingRegression,
        "security" => T::FindingSecurity,
        "test_manipulation" => T::FindingTests,
        "secret" => T::FindingSecret,
        "symptom_patch" => T::FindingSymptom,
        _ => return kind.to_owned(),
    };
    name.text(l).to_owned()
}

pub(super) fn vendor(l: Locale, id: &str) -> String {
    let key = match id {
        "anthropic" => MessageKey::ValueVendorAnthropic,
        "google" => MessageKey::ValueVendorGoogle,
        "openai" => MessageKey::ValueVendorOpenai,
        _ => return plain(id),
    };
    word(l, key)
}

/// A route in words: its CLI, its model and how hard it works. The alias of a model is the
/// person's own name, except for the two that orch ships. The part that says which login or
/// key pays stands only where another route of `among` would read the same.
pub(super) fn route(l: Locale, id: &str, among: &[&str]) -> String {
    let parts = |id: &str| <[String; 4]>::try_from(id.split('.').map(plain).collect::<Vec<_>>());
    let Ok([cli, account, alias, effort]) = parts(id) else {
        return plain(id);
    };
    let mut others = among.iter().filter_map(|other| parts(other).ok());
    let twin = others.any(|[c, a, m, e]| a != account && [&c, &m, &e] == [&cli, &alias, &effort]);
    let model = match alias.as_str() {
        "default" => T::RouteDefault.text(l),
        "alt_tier" => T::RouteAltTier.text(l),
        own => own,
    };
    let account = if twin {
        format!("{account} · ")
    } else {
        String::new()
    };
    format!("{cli} · {account}{model} · {effort}")
}

/// A route by its name and its id, where the person matches it to `routes.toml`.
pub(super) fn route_and_id(l: Locale, id: &str) -> String {
    match (route(l, id, &[]), plain(id)) {
        (name, id) if name == id => id,
        (name, id) => format!("{name} ({id})"),
    }
}

pub(super) fn proof_kind(l: Locale, kind: ProofKind) -> String {
    let key = match kind {
        ProofKind::Screenshot => MessageKey::ProofScreenshot,
        ProofKind::StateChart => MessageKey::ProofStateChart,
        ProofKind::HttpCheck => MessageKey::ProofHttpCheck,
        ProofKind::DomCheck => MessageKey::ProofDomCheck,
        ProofKind::CliTranscript => MessageKey::ProofCliTranscript,
        ProofKind::Metric => MessageKey::ProofMetric,
        ProofKind::LimitCheck => MessageKey::ProofLimitCheck,
        _ => return kind.as_str().to_owned(),
    };
    word(l, key)
}

/// The name of a model: the one that answered, else the one the CLI names, else the one asked for.
pub(super) fn model_name(m: &ModelInfo) -> Option<String> {
    let name = m.served.last().or(m.reported.as_ref());
    let name = name.or(m.requested.as_ref()).or(m.alias.as_ref());
    name.map(|name| plain(name))
}

// A package request targets a D id, not the card waiting for the package.
// Never extract an id from a title, tool output, or the text of a message.
fn affected_card(item: &TodoItem) -> Option<&str> {
    item.target
        .as_ref()
        .filter(|target| target.kind == Kind::Card)
        .map(|target| target.id.as_str())
        .or_else(|| {
            item.package
                .as_ref()
                .map(|request| request.card_id.as_str())
        })
        .or_else(|| {
            item.premise_report
                .as_ref()
                .map(|report| report.card_id.as_str())
        })
}

/// What a landing row says of the draft PR (§25.6): why there is none to choose, or what went
/// wrong with the last one, and whether one went wrong.
pub(super) fn draft_pr(item: &TodoItem) -> Option<(T, bool)> {
    if item.kind != TodoKind::LandingPending {
        return None;
    }
    let code = item.detail.as_ref()?.text.strip_prefix("draft_pr:")?;
    // One went wrong, and this is what stands in the way now.
    if let Some(now) = code.strip_prefix("failed:") {
        return draft_pr_word(now).map(|(why, _)| (why, true));
    }
    draft_pr_word(code)
}

fn draft_pr_word(word: &str) -> Option<(T, bool)> {
    Some(match word {
        "no_remote" => (T::DraftNoRemote, false),
        "folder_config" => (T::DraftFolderConfig, false),
        "no_gh" => (T::DraftNoGh, false),
        "no_login" => (T::DraftNoLogin, false),
        "no_access" => (T::DraftNoAccess, false),
        "no_push" => (T::DraftNoPush, false),
        "one_judge" => (T::DraftOneJudge, false),
        "not_ready" => (T::DraftNotReady, true),
        "changed" => (T::DraftChanged, true),
        "no_base" => (T::DraftNoBase, true),
        "branch_taken" => (T::DraftBranchTaken, true),
        "push_failed" => (T::DraftPushFailed, true),
        "pr_failed" => (T::DraftPrFailed, true),
        _ => return None,
    })
}

/// The line of a banner. After an undo one names what is still on the remote, and only its kind
/// says that it is that.
pub(super) fn banner_text(l: Locale, banner: &orch_contract::Banner) -> String {
    match banner.message.args.get("ref") {
        Some(Scalar::Str(place)) if banner.kind == "landing_remote" => {
            T::RemoteStays.fill(l, &[("place", &plain(place))])
        }
        _ => notice(l, &banner.message),
    }
}

/// The CLI whose login is gone and the command that brings it back. The row of a manager that
/// has no route at all asks about no single CLI.
fn lost_login(item: &TodoItem) -> Option<(&'static str, &'static str)> {
    if !matches!(item.kind, TodoKind::CredentialMissing | TodoKind::AgyLogin) {
        return None;
    }
    let mut params = item.actions.iter().flat_map(|a| &a.params);
    let harness = params.find(|p| p.name == "harness")?.choices.first()?;
    Some(match harness.value.as_str() {
        "claude" => ("Claude", "claude auth login"),
        "agy" => ("agy", "orch login agy"),
        "codex" => ("Codex", "orch login codex"),
        _ => return None,
    })
}

/// The accounts passed over for the design of a goal that waits for one (§27.7 `PlanningWait`).
fn passed_over<'a>(item: &TodoItem, snapshot: &'a Snapshot) -> &'a [RouteSkip] {
    let goal = item
        .target
        .as_ref()
        .filter(|_| item.title.key == MessageKey::TodoPhase0WaitingNoRouteTitle);
    goal.and_then(|goal| snapshot.phase0.iter().find(|s| s.goal_id == goal.id))
        .and_then(|session| session.waiting.as_ref())
        .map_or(&[], |wait| &wait.skipped)
}

/// One target of a stop, in words.
pub(super) fn stopped(s: &Snapshot, scope: &str, target: &str) -> String {
    let l = s.modes.locale;
    let (text, name) = match scope {
        "vendor" => (T::StopVendor, vendor(l, target)),
        "offering" => {
            let routes = s.engine.stops.iter().filter(|s| s.scope == "offering");
            let routes: Vec<_> = routes.flat_map(|s| &s.targets).map(|t| &**t).collect();
            (T::StopRoute, route(l, target, &routes))
        }
        "repo" => (T::StopRepo, plain(target)),
        "card" => return plain(target),
        _ => return format!("{} {}", plain(scope), plain(target)),
    };
    text.fill(l, &[("name", &name)])
}

/// What a stop covers that has no card of its own on the row. The id of the row has only its
/// target; the stops of the engine have the scope too.
fn stopped_part(item: &TodoItem, snapshot: &Snapshot) -> String {
    let id = &item.item_id;
    let target = id.split_once(':').map_or(id.as_str(), |(_, target)| target);
    let mut stops = snapshot.engine.stops.iter();
    let stop = stops.find(|s| s.targets.iter().any(|t| t == target));
    stop.map_or_else(
        || plain(target),
        |stop| stopped(snapshot, &stop.scope, target),
    )
}

pub(super) fn ecosystem_label(l: Locale, ecosystem: Ecosystem) -> &'static str {
    match ecosystem {
        Ecosystem::Pypi => "PyPI",
        Ecosystem::Npm => "npm",
        Ecosystem::Crates => "crates.io",
        Ecosystem::Go => "Go",
        Ecosystem::System => T::EcoSystem.text(l),
        _ => T::EcoUnknown.text(l),
    }
}

/// The engine names only the first files of a change, which would look like all of them.
pub(super) fn files_left_out(flag: &orch_contract::OneWayFlag) -> String {
    let more = flag.paths_left_out.filter(|n| *n > 0);
    more.map_or_else(String::new, |n| format!(" · … +{n}"))
}

/// A person knows no briefing and no repository by its id.
fn names_nothing(target: &TargetRef) -> bool {
    matches!(target.kind, Kind::Briefing | Kind::Repo)
}

fn decision(item: &TodoItem, snapshot: &Snapshot) -> Decision {
    use TodoKind::*;
    let l = snapshot.modes.locale;
    let fallback;
    let kind = match item.kind {
        ResumeAll => T::KindResumeAll.text(l),
        ResumePause => T::KindResumePause.text(l),
        // The other title says that the repository changed outside orch.
        ResumeScope if item.title.key == MessageKey::TodoResumeScopeTitle => {
            T::KindResumeScope.text(l)
        }
        Unhold => T::KindUnhold.text(l),
        PackageRequest => match item.package.as_ref().map(|request| request.change) {
            Some(PackageChange::Add) => T::KindPackageAdd.text(l),
            Some(PackageChange::Upgrade) => T::KindPackageUp.text(l),
            Some(PackageChange::Remove) => T::KindPackageOut.text(l),
            _ => T::KindPackage.text(l),
        },
        OneWayReview => T::KindOneWay.text(l),
        ProofFailed => T::KindProof.text(l),
        HillclimbDecision => T::KindHillclimb.text(l),
        // The other title says that no account can design the goal now.
        Phase0Waiting if item.title.key == MessageKey::TodoPhase0WaitingTitle => {
            T::KindPhase0.text(l)
        }
        PrepFailed => T::KindPrep.text(l),
        PlanFailed => T::KindPlan.text(l),
        Se4Approval | Se4Unknown => T::KindOutside.text(l),
        CredentialMissing if lost_login(item).is_none() => T::KindNoRoute.text(l),
        CredentialMissing | AgyLogin | OfferingToken => T::KindAccount.text(l),
        NoCrossVerifier => T::KindNoCross.text(l),
        BaselineBlocked => T::KindBaseline.text(l),
        // The other title counts the places to correct: there is nothing to confirm yet.
        ControlApply if item.title.key != MessageKey::TodoControlApplyRefusedTitle => {
            T::KindControl.text(l)
        }
        DecisionConfirm => T::KindConfirm.text(l),
        ArenaResult => T::KindArena.text(l),
        LandingPending => T::KindLanding.text(l),
        _ => {
            fallback = notice(snapshot.modes.locale, &item.title);
            fallback.as_str()
        }
    };
    let mut title = plain(kind);
    if let Some(request) = &item.package {
        // Keep the typed ecosystem visible before potentially long worker text.
        let name = item
            .title
            .text_args
            .get("package")
            .filter(|text| text.origin == TextOrigin::Worker)
            .map_or(&request.name, |text| &text.text);
        title.push_str(&format!(
            " · {} · {}",
            ecosystem_label(l, request.ecosystem),
            plain(name)
        ));
    } else if let Some(text) = item.title.text_args.get("lineage") {
        title.push_str(&format!(" · {}", plain(&text.text)));
    }
    let name = match (&item.target, item.kind) {
        (Some(target), _) if names_nothing(target) => String::new(),
        (Some(target), _) => plain(&target.id),
        (None, ResumeScope) => stopped_part(item, snapshot),
        // The title says it all.
        (None, _) => String::new(),
    };
    let subject = affected_card(item).map_or_else(|| name.clone(), plain);
    let mut detail = name;
    // A row about a login names no target, so it says what the person can do (§6.3, §23.1).
    if let Some((cli, command)) = lost_login(item) {
        let values = [("cli", cli), ("command", command)];
        detail = T::LostLogin.fill(snapshot.modes.locale, &values);
    } else if item.kind == CredentialMissing && item.target.is_none() {
        detail = T::NoRouteLogin.text(snapshot.modes.locale).into();
    }
    // Why a draft PR cannot be chosen is for the page where one chooses. What went wrong with
    // one that was chosen is news here too.
    let said = item.detail.as_ref().and_then(|text| match draft_pr(item) {
        Some((why, failed)) => failed.then(|| why.text(l).to_owned()),
        // A reason of a newer engine has no words here, and its code is none (§25.6).
        None if item.kind == LandingPending && text.text.starts_with("draft_pr:") => None,
        None => Some(plain(&text.text)),
    });
    if let Some(text) = said {
        if !detail.is_empty() {
            detail.push_str(" · ");
        }
        detail.push_str(&text);
    }
    if let Some(off) = &item.route_off {
        if !detail.is_empty() {
            detail.push_str(" · ");
        }
        detail.push_str(&notice(l, &off.reason));
    }
    let passed = passed_over(item, snapshot);
    let routes: Vec<_> = passed.iter().map(|skip| &*skip.offering_id).collect();
    for skip in passed {
        let why = notice(l, &skip.reason);
        let route = route(l, &skip.offering_id, &routes);
        detail.push_str(&format!(" · {route}: {why}"));
    }
    let mut fields = vec![];
    for flag in &item.one_way {
        fields.push((
            T::FieldPaths.text(l),
            flag.paths
                .iter()
                .map(|v| plain(v))
                .collect::<Vec<_>>()
                .join(" · ")
                + &files_left_out(flag),
        ));
        fields.push((T::FieldRisk.text(l), notice(l, &flag.why)));
        fields.push((T::FieldUndo.text(l), notice(l, &flag.undo)));
        if let Some(note) = &flag.judge_note {
            fields.push((T::FieldJudge.text(l), plain(&note.text)));
        }
    }
    if let Some(package) = &item.package {
        fields.push((
            T::FieldRequest.text(l),
            format!(
                "{} · {} · {} {}",
                plain(&package.card_id),
                ecosystem_label(l, package.ecosystem),
                plain(&package.name),
                plain(package.version_spec.as_deref().unwrap_or(""))
            ),
        ));
        fields.push((T::FieldReason.text(l), plain(&package.reason.text)));
    }
    if let Some(card) =
        affected_card(item).and_then(|id| snapshot.cards.iter().find(|card| card.card_id == id))
    {
        fields.push((
            T::FieldCard.text(l),
            format!("{} · {}", plain(&card.goal_id), plain(&card.title.text)),
        ));
        if let Some(hold) = &card.hold {
            use orch_contract::HoldKind::*;
            let why = match hold.hold_kind {
                Blocked if let Some(why) = skipped(snapshot, card) => {
                    why.text(snapshot.modes.locale)
                }
                Strikes => T::WhyStrikes.fill(l, &[("n", &hold.strikes.to_string())]),
                Blocked => T::WhyBlocked.text(l).into(),
                Overlap => T::WhyOverlap.text(l).into(),
                OneWay => T::WhyOneWay.text(l).into(),
                HumanUndo => T::WhyUndone.text(l).into(),
                Infra => T::WhyInfra.text(l).into(),
                _ => T::WhyOther.text(l).into(),
            };
            fields.push((T::FieldHold.text(l), why));
        }
    }
    let seconds = (snapshot.at - item.created_at).max(0.) as u64;
    let age = if seconds < 60 {
        T::TimeSeconds.fill(l, &[("s", &seconds.to_string())])
    } else {
        T::TimeMinutes.fill(l, &[("m", &(seconds / 60).to_string())])
    };
    Decision {
        identity: Some((item.item_id.clone(), item.version)),
        subject: if subject.is_empty() {
            title.clone()
        } else {
            subject
        },
        title,
        detail,
        age,
        risk: if !item.one_way.is_empty() {
            T::RiskOneWay.text(l)
        } else {
            match item.level {
                Level::High => T::RiskHigh.text(l),
                Level::Warn => T::RiskWarn.text(l),
                _ => T::RiskOther.text(l),
            }
        }
        .into(),
        fields,
        ..Decision::default()
    }
}

/// Why a card that is not running does not move.
pub(super) struct Stall<'a> {
    why: T,
    /// The card it waits for, if the snapshot has it.
    on: Option<&'a CardRow>,
    seconds: Option<u64>,
}

/// The skipped card that put this one on hold. The hold is `blocked` like the one of a worker
/// that reported a block, but here no worker reported anything.
pub(super) fn skipped<'a>(s: &'a Snapshot, card: &CardRow) -> Option<Stall<'a>> {
    stall(s, card).filter(|stall| stall.why == T::StallSkipped)
}

impl Stall<'_> {
    pub(super) fn text(&self, l: Locale) -> String {
        let mut text = self.why.text(l).to_owned();
        if let Some(card) = self.on {
            let title = &card.title;
            let more = if title.truncated { "…" } else { "" };
            text.push_str(&format!(
                ": {} [{}] {}{more}",
                plain(&card.card_id),
                i18n::source_label(l, title.origin),
                plain(&title.text)
            ));
        }
        if let Some(seconds) = self.seconds {
            text.push_str(&format!(" {seconds}"));
        }
        text
    }

    /// Whether the card stays where it is until something outside the work changes, and no row
    /// about the engine, a place or a decision says so already.
    fn blocks(&self, s: &Snapshot, engine_blocked: bool) -> bool {
        let asked = |kind| s.todo.decide_now.iter().any(|item| item.kind == kind);
        match self.why {
            T::StallNoRoute => {
                // A limit that is used up has no row of its own.
                let mut skipped = s.orchestration.roles.iter().flat_map(|role| &role.skipped);
                let mut stops = s.engine.stops.iter();
                skipped.any(|route| route.reason.key == MessageKey::RouteSkipLimitExhausted)
                    || !(asked(TodoKind::CredentialMissing)
                        || asked(TodoKind::AgyLogin)
                        || asked(TodoKind::CliStopped)
                        || asked(TodoKind::ResumeScope)
                            && stops.any(|s| matches!(s.scope.as_str(), "vendor" | "offering")))
            }
            T::StallLease => !engine_blocked,
            T::StallAdmission => s.places.iter().all(|p| p.blocked_reason.is_none()),
            T::StallRepoChanged => s.todo.decide_now.iter().all(|i| i.repo_changes.is_none()),
            T::StallOneModel => !asked(TodoKind::NoCrossVerifier),
            T::StallBaseline => !asked(TodoKind::BaselineBlocked),
            T::StallEnvironment
            | T::StallCard
            | T::StallQueueStopped
            | T::StallCheck
            | T::StallWorker
            | T::StallNoBuild
            | T::StallUnreadable
            | T::CardEnv => true,
            _ => false,
        }
    }
}

/// Why a card does not move. A card with the field `stall` is told by it alone (DESIGN.md
/// §27.4), any other by the text form of an engine that does not send the field. A reason that
/// this version does not know is told by its class; an unknown class gives none, and so does a
/// reason that the state already says. The words of the engine never reach the screen.
pub(super) fn stall<'a>(s: &'a Snapshot, card: &CardRow) -> Option<Stall<'a>> {
    if card.state == CardState::Running {
        return None;
    }
    match &card.stall {
        Some(stall) => {
            let class = stall.reason.class();
            let class = class.as_ref().unwrap_or(&stall.class).as_str();
            let on = stall.blocked_by.as_deref();
            let on = on.filter(|_| stall.reason.names_a_card());
            told(s, card, class, stall.reason.as_str(), on, card.retry_at)
        }
        None => coded(s, card),
    }
}

/// The text form: `<class>:<reason> [card id or time]` in the object of the activity. Anything
/// that does not fit it gives no reason.
fn coded<'a>(s: &'a Snapshot, card: &CardRow) -> Option<Stall<'a>> {
    let object = card.activity.as_ref()?.object.as_ref()?;
    if object.origin != TextOrigin::Engine || object.truncated {
        return None;
    }
    let (code, arg) = match object.text.split_once(' ') {
        Some((code, arg)) => (code, Some(arg)),
        None => (object.text.as_str(), None),
    };
    let (class, reason) = code.split_once(':')?;
    let word = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
    let well_formed = !reason.is_empty()
        && reason.len() <= 64
        && reason.bytes().all(word)
        && arg
            .is_none_or(|a| (1..=64).contains(&a.len()) && a.bytes().all(|b| b.is_ascii_graphic()));
    if !well_formed {
        return None;
    }
    let mut at = None;
    match (class, reason) {
        ("environment", "retry_at") => {
            let time = arg.filter(|a| a.len() <= 12 && a.bytes().all(|b| b.is_ascii_digit()))?;
            at = Some(time.parse().ok()?);
        }
        ("order", "dependency" | "awaits_build" | "behind") | ("card", "dependency_skipped") => {
            arg?;
        }
        _ => {}
    }
    told(s, card, class, reason, arg, at)
}

/// The words for a reason, the card `on` that it is about and the time `at` of the next try.
fn told<'a>(
    s: &'a Snapshot,
    card: &CardRow,
    class: &str,
    reason: &str,
    on: Option<&str>,
    at: Option<f64>,
) -> Option<Stall<'a>> {
    let general = match class {
        "environment" => T::StallEnvironment,
        "implementation" => T::StallImplementation,
        "card" => T::StallCard,
        "order" => T::StallOrder,
        "person" => T::StallPerson,
        _ => return None,
    };
    let plainly = |why| Stall {
        why,
        on: None,
        seconds: None,
    };
    let named = on.and_then(|id| s.cards.iter().find(|c| c.card_id == id));
    let known = match (class, reason) {
        ("environment", "retry_at") => {
            // Without the time only the class is known: not that it has passed.
            let (why, seconds) = at.map_or((general, None), |at| retry(s.at, at));
            return Some(Stall {
                why,
                on: None,
                seconds,
            });
        }
        ("order", "dependency" | "awaits_build" | "behind") => {
            return Some(Stall {
                why: match reason {
                    "dependency" => T::StallDependency,
                    "awaits_build" => T::StallAwaitsBuild,
                    _ => T::StallBehind,
                },
                on: named,
                seconds: None,
            });
        }
        ("card", "dependency_skipped") => {
            let blocked =
                card.hold.as_ref().map(|h| h.hold_kind) == Some(orch_contract::HoldKind::Blocked);
            return (card.state == CardState::Held && blocked).then_some(Stall {
                why: T::StallSkipped,
                on: named,
                seconds: None,
            });
        }
        // Nothing is in its way, which explains nothing.
        ("order", "next_step") => return None,
        ("environment", "waiting_env") if card.state == CardState::WaitingEnv => return None,
        // Where the card has a stage, that says it.
        ("person", "one_way_review") => {
            if card.activity.as_ref().is_some_and(|a| a.stage.is_some()) {
                return None;
            }
            T::StallOneWay
        }
        ("implementation", "held_strikes") => T::HeldStrikes,
        ("environment", "held_infra") => T::HeldInfra,
        ("order", "held_overlap") => T::HeldOverlap,
        ("person", "held_human_undo") => T::HeldUndo,
        ("person", "held_one_way") => T::HeldOneWay,
        ("card", "held_card_problem") => T::HeldCard,
        ("card", "held_blocked") => T::HeldBlocked,
        ("person", "stopped") => T::WhyHuman,
        ("person", "paused") => T::StallPaused,
        ("order", "goal_not_active") => T::StallGoal,
        ("order", "lineage_held") => T::StallLineage,
        ("order", "merge_queue_full") => T::StallQueueFull,
        ("person" | "order", "worker_limit") => T::StallWorkerLimit,
        ("person", "mac_off") => T::StallMacOff,
        ("order", "undo_checks") => T::StallUndoChecks,
        ("card", "no_build") => T::StallNoBuild,
        ("card", "unreadable") => T::StallUnreadable,
        ("environment", "no_route") => T::StallNoRoute,
        // Not a person's pause. How it ends depends on more than this card (a goal that was
        // under way needs `recovery_resume`), so the recovery row says that, not the reason.
        ("environment", "lease_lost") => T::StallLease,
        ("environment", "merge_queue_stopped") => T::StallQueueStopped,
        ("environment", "repo_changed") => T::StallRepoChanged,
        ("environment", "no_cross_verifier") => T::StallOneModel,
        ("environment", "waiting_env") => T::CardEnv,
        ("environment", "environment_check_failed") => T::StallCheck,
        ("environment", "baseline_unusable") => T::StallBaseline,
        ("environment", "worker_unavailable") => T::StallWorker,
        ("environment", "admission") => T::StallAdmission,
        _ => return Some(plainly(general)),
    };
    // None of these takes an argument.
    on.is_none().then(|| plainly(known))
}

/// The seconds until a retry, by the clock of the snapshot. A time that has passed says only
/// that: whether the engine tried again is for the engine to report.
fn retry(now: f64, at: f64) -> (T, Option<u64>) {
    let left = (at - now).ceil();
    if left > 0.0 {
        (T::StallRetry, Some(left as u64))
    } else {
        (T::StallRetryPast, None)
    }
}

fn job(l: Locale, card: &CardRow) -> Option<Job> {
    use CardState::*;
    let verb = card.activity.as_ref().map(|a| a.verb);
    // Sentinel 7 suppresses the timeline when the current phase is unknown.
    let (stage, action) = match card.state {
        Merged | Pinned | Cancelled => return None,
        Waiting => (7, T::CardWaiting.text(l)),
        Ready => (7, T::CardReady.text(l)),
        WaitingEnv => (7, T::WaitsEnv.text(l)),
        Stopped => (7, T::CardStopped.text(l)),
        Held => (7, T::CardHeld.text(l)),
        Running => {
            let phase = match card.kind {
                CardKind::Plan => 0,
                CardKind::Test => 1,
                CardKind::Build => 2,
                _ => 7,
            };
            let activity = match verb {
                Some(ActivityVerb::Editing) => T::DoEditing.text(l),
                Some(ActivityVerb::Reading) => T::DoReading.text(l),
                Some(ActivityVerb::Running) => T::DoCommand.text(l),
                Some(ActivityVerb::Compacting) => T::DoCompact.text(l),
                Some(ActivityVerb::Idle) => T::DoIdle.text(l),
                Some(ActivityVerb::Testing) => T::DoTesting.text(l),
                Some(ActivityVerb::WaitingLimit) => T::DoLimit.text(l),
                Some(ActivityVerb::Retrying) => T::DoRetry.text(l),
                Some(ActivityVerb::PremiseReview) => T::PremiseReview.text(l),
                Some(ActivityVerb::Thinking) => T::DoThinking.text(l),
                _ => T::CardRunning.text(l),
            };
            (phase, activity)
        }
        Checking if verb == Some(ActivityVerb::Proving) => (4, T::DoProof.text(l)),
        RedCheck | Checking => (3, T::CardChecking.text(l)),
        Judging => (5, T::CardJudging.text(l)),
        Queued => (6, T::CardQueued.text(l)),
        Merging => (6, T::CardMerging.text(l)),
        _ => (7, T::StageUnknown.text(l)),
    };
    // The engine names the step of a check, a judgement or a merge itself (§26.2).
    let step = card.activity.as_ref().and_then(|a| a.stage.as_ref());
    let step = step.map(|stage| notice(l, stage));
    let action = step.as_deref().unwrap_or(action);
    // On a card that does not run it is the engine's reason (see `stall`), not what it works on.
    let line = card.activity.as_ref().filter(|_| card.state == Running);
    let object = line.and_then(|a| a.object.as_ref());
    let agent = card
        .model
        .as_ref()
        .map_or("—", |m| metrics::agent_code(&m.harness));
    let memory_key = card
        .attempt_id
        .as_deref()
        .filter(|id| {
            card.state == Running
                && matches!(card.place.as_deref(), Some("local" | "mac"))
                && metrics::valid_id(&card.card_id, Kind::Card)
                && metrics::valid_id(id, Kind::Attempt)
        })
        .map(|id| metrics::worker_label(agent, &card.card_id, id));
    // The engine decides when a running card is idle (§26.2). Its last
    // activity can be much more recent than the start of the attempt.
    let seconds = match (card.state, card.activity.as_ref()) {
        (Running, Some(line)) if line.verb == ActivityVerb::Idle => Some(line.idle_s),
        _ => card.elapsed_s,
    };
    let time = seconds.map(|s| T::TimeSeconds.fill(l, &[("s", &s.to_string())]));
    let left = card.eta.as_ref().and_then(|eta| left(l, eta));
    let detail: Vec<String> = [Some(action.into()), time, left]
        .into_iter()
        .flatten()
        .collect();
    Some(Job {
        id: plain(&card.card_id),
        memory_key,
        title: plain(&card.title.text),
        agent: agent.into(),
        stage,
        issue: matches!(card.state, Held | WaitingEnv | Stopped)
            || (card.state == Running && verb == Some(ActivityVerb::WaitingLimit)),
        detail: detail.join(" · "),
        object: object.map(|o| plain(&o.text)),
        model: card.model.as_ref().and_then(model_name),
    })
}

pub(super) fn worker_card(agent: &str, id: &str) -> String {
    if matches!(agent, "C" | "X" | "G") {
        format!("{agent}·{id}")
    } else {
        id.to_owned()
    }
}

// Count affected cards once and preserve every pending decision in its
// priority order. Keep host failures and independent requests separate.
fn group_blockers(
    board: &mut Board,
    todos: &[&TodoItem],
    snapshot: &Snapshot,
    engine_blocked: bool,
) {
    let l = snapshot.modes.locale;
    let mut by_card = HashMap::new();
    let mut explained = HashSet::new();
    let blockers = &mut board.blockers;
    if engine_blocked {
        blockers.push(T::HomeEngine.fill(l, &[("state", &board.status)]));
    }
    for (i, (item, decision)) in todos.iter().zip(&board.decisions).enumerate() {
        let action = match item.kind {
            TodoKind::Unhold => T::ActUnhold.text(l),
            TodoKind::ResumeScope => T::ActResume.text(l),
            _ => &decision.title,
        };
        let number = T::DecisionNo.fill(l, &[("n", &(i + 1).to_string())]);
        let reason = format!("{action} · {} · {number}", decision.age);
        if engine_blocked && matches!(item.kind, TodoKind::ResumeAll | TodoKind::ResumePause) {
            blockers[0].push_str(&format!(" · {reason}"));
        } else if let Some(id) = affected_card(item) {
            let row = *by_card.entry(id).or_insert_with(|| {
                blockers.push(plain(id));
                blockers.len() - 1
            });
            match item.kind {
                TodoKind::Unhold => {
                    explained.insert((id, CardState::Held));
                }
                TodoKind::ResumeScope => {
                    explained.insert((id, CardState::Stopped));
                }
                _ => {}
            }
            blockers[row].push_str(&format!(" · {reason}"));
        } else if let Some(target) = item.target.as_ref().filter(|t| !names_nothing(t)) {
            blockers.push(format!("{} · {reason}", plain(&target.id)));
        } else if item.kind == TodoKind::ResumeScope {
            blockers.push(format!("{} · {reason}", decision.subject));
        } else {
            blockers.push(reason);
        }
    }
    let mut stuck: Vec<(T, Vec<String>)> = Vec::new();
    for card in &snapshot.cards {
        let Some(mut row) = job(l, card) else {
            continue;
        };
        // Last, so that a narrow row loses the reason before the state.
        let why = stall(snapshot, card);
        if let Some(why) = &why {
            row.detail.push_str(&format!(" · {}", why.text(l)));
        }
        if let Some(&index) = by_card.get(card.card_id.as_str()) {
            if row.agent != "—" {
                blockers[index] = worker_card(&row.agent, &blockers[index]);
            }
            // A second decision may already explain the card status.
            if row.issue && !explained.contains(&(card.card_id.as_str(), card.state)) {
                blockers[index].push_str(&format!(" · {}", row.detail));
            }
        } else if row.issue {
            blockers.push(format!(
                "{} · {}",
                worker_card(&row.agent, &row.id),
                row.detail
            ));
        } else if let Some(why) = why.filter(|why| why.blocks(snapshot, engine_blocked)) {
            match stuck.iter_mut().find(|(cause, _)| *cause == why.why) {
                Some((_, cards)) => cards.push(row.id.clone()),
                None => stuck.push((why.why, vec![row.id.clone()])),
            }
        }
        board.jobs.push(row);
    }
    // One cause can keep every card, so it is one row.
    let stuck = stuck.into_iter();
    blockers.extend(stuck.map(|(why, cards)| format!("{} · {}", why.text(l), cards.join(", "))));
    board.jobs.sort_by_key(|j| !j.issue);
}

/// The decisions, the most urgent first and the oldest first among equals.
pub(super) fn decide_order(snapshot: &Snapshot) -> Vec<&TodoItem> {
    let mut todos: Vec<_> = snapshot.todo.decide_now.iter().collect();
    todos.sort_by(|a, b| {
        let rank = |level| match level {
            Level::High => 0,
            Level::Warn => 1,
            _ => 2,
        };
        rank(a.level)
            .cmp(&rank(b.level))
            .then_with(|| a.created_at.total_cmp(&b.created_at))
    });
    todos
}

/// What happened to goals while no engine or no screen was there (§26.6).
fn recovery(snapshot: &Snapshot) -> Option<Banner> {
    const TITLE: usize = 20;
    let (l, recovery) = (snapshot.modes.locale, snapshot.recovery.as_ref()?);
    let text = match recovery.cause.as_str() {
        "restart" => T::BannerResumed,
        "lease_lost" => T::BannerInterrupted,
        _ => return None,
    };
    let first = recovery.goal_ids.first()?;
    let mut goals = plain(first);
    let mut rows = snapshot.goals.iter();
    if let Some(row) = rows.find(|g| g.goal_id == *first) {
        let title = plain(&row.title.text);
        let cut = title.chars().count() > TITLE;
        let title: String = title.chars().take(TITLE).collect();
        goals.push_str(&format!(" '{title}{}'", if cut { "…" } else { "" }));
    }
    if let more @ 1.. = recovery.goal_ids.len() - 1 {
        goals = T::BannerMore.fill(l, &[("goal", &goals), ("n", &more.to_string())]);
    }
    let cards = recovery.cards_left.to_string();
    Some(Banner {
        text: text.fill(l, &[("goals", &goals), ("cards", &cards)]),
        key: T::BannerClose.text(l),
        closes: Some(format!(
            "{} {} {}",
            snapshot.run_id,
            recovery.cause,
            recovery.goal_ids.join(" ")
        )),
        asks: false,
    })
}

fn banners(snapshot: &Snapshot) -> Vec<Banner> {
    let rows = snapshot.banners.iter();
    let rows = rows.filter(|b| b.expires_at.is_none_or(|at| at > snapshot.at));
    let summary = |id: &str| id.starts_with("away:") || id.starts_with("morning:");
    let rows = rows.map(|b| Banner {
        text: banner_text(snapshot.modes.locale, b),
        key: if summary(&b.banner_id) { "b" } else { "" },
        closes: None,
        asks: false,
    });
    recovery(snapshot).into_iter().chain(rows).collect()
}

pub(super) fn project(snapshot: &Snapshot) -> Board {
    let l = snapshot.modes.locale;
    let all_stopped = snapshot.engine.stops.iter().any(|stop| stop.scope == "all");
    // A queue pause blocks new attempts but leaves running cards alone (§26.7).
    let stopped = all_stopped
        || matches!(
            snapshot.engine.state,
            EngineState::Stopped | EngineState::Offline
        );
    let engine_blocked = stopped || snapshot.engine.state == EngineState::Paused;
    let status = match snapshot.engine.state {
        EngineState::Running | EngineState::Paused if all_stopped => T::EngineAllStopped.text(l),
        EngineState::Running => T::CardRunning.text(l),
        EngineState::Paused => T::EngineIsPaused.text(l),
        EngineState::Starting => T::EngineIsStarting.text(l),
        EngineState::Stopped => T::CardStopped.text(l),
        EngineState::Degraded => T::EngineIsDegraded.text(l),
        EngineState::Offline => T::EngineOffline.text(l),
        _ => T::EngineUnknown.text(l),
    };
    let todos = decide_order(snapshot);
    let mut notes: Vec<_> = snapshot.todo.fyi.iter().collect();
    notes.sort_by(|a, b| b.created_at.total_cmp(&a.created_at));
    let goals = goal_order(snapshot);
    let mut board = Board {
        run_id: Some(snapshot.run_id.clone()),
        status: status.into(),
        stopped,
        merged: snapshot.counters.merged_today,
        running: Some(snapshot.counters.running),
        queue: Some((snapshot.counters.judging, snapshot.counters.merge_queue)),
        heartbeat_age: snapshot
            .engine
            .heartbeat_age_s
            .filter(|v| v.is_finite() && *v >= 0.)
            .map(|secs| secs as u64),
        goals: goals
            .iter()
            .map(|g| Goal {
                title: format!("{}  {}", plain(&g.goal_id), plain(&g.title.text)),
                states: goal_states(g, snapshot),
                merged: g.cards_merged,
                total: g.cards_total,
                playbook: playbook(snapshot.modes.locale, g.playbook),
                flags: goal_flags(g, snapshot),
                step: (g.stage.as_ref().map(|stage| notice(l, stage))).or_else(|| milestone(g)),
                left: g.eta.as_ref().and_then(|eta| left(l, eta)),
                pipe: pipeline(g, snapshot),
            })
            .collect(),
        decisions: todos
            .iter()
            .map(|item| decision(item, snapshot))
            .chain(notes.into_iter().map(|item| Decision {
                fyi: true,
                ..decision(item, snapshot)
            }))
            .collect(),
        limits: snapshot
            .limits
            .iter()
            .map(|row| limit(l, &snapshot.limits, row, snapshot.at))
            .collect(),
        banners: banners(snapshot),
        facts: Some(Facts::new(snapshot)),
        pressure: snapshot.places.iter().any(presses),
        ..Board::default()
    };
    group_blockers(&mut board, &todos, snapshot, engine_blocked);
    place_constraints(&mut board, snapshot, engine_blocked);
    board
}

/// The goals that still run, the newest first, then the ended ones. The home has room for three,
/// and an order by id does not move a row while the person reads it.
fn goal_order(snapshot: &Snapshot) -> Vec<&GoalRow> {
    use GoalPhase::*;
    let mut goals: Vec<_> = snapshot.goals.iter().rev().collect();
    goals.sort_by_key(|g| matches!(g.phase, Landed | Done | SeedOnly | Cancelled));
    goals
}

/// What holds for this goal and not for every one (§26.1).
fn goal_flags(goal: &GoalRow, snapshot: &Snapshot) -> Vec<Badge> {
    let l = snapshot.modes.locale;
    let mut flags = Vec::new();
    if goal.approval_mode != snapshot.modes.approval_default {
        flags.push(facts::approval(l, goal.approval_mode));
    }
    if goal.metric_scoring == Some(MetricScoring::Local) {
        flags.push((T::BadgeMetricOpen.text(l).into(), GOLD));
    }
    flags
}

/// Where the cards of a goal are: at work, before the judge, waiting for the person, and merged.
/// The second text leaves the merged ones out, which the count of the row has too.
fn pipeline(goal: &GoalRow, s: &Snapshot) -> Vec<String> {
    let l = s.modes.locale;
    let rows = &s.todo.decide_now;
    let asks = |c: &CardRow| {
        rows.iter().any(|row| {
            affected_card(row) == Some(c.card_id.as_str())
                || row.covers.iter().flatten().any(|id| *id == c.card_id)
        })
    };
    let [mut build, mut judge, mut you] = [0; 3];
    for card in s.cards.iter().filter(|c| c.goal_id == goal.goal_id) {
        match card.state {
            _ if asks(card) => you += 1,
            CardState::Running | CardState::Checking | CardState::RedCheck => build += 1,
            CardState::Judging => judge += 1,
            _ => {}
        }
    }
    let part = |text: T, n: i64| text.fill(l, &[("n", &n.to_string())]);
    let parts = [
        (T::PipeBuild, build),
        (T::PipeJudge, judge),
        (T::PipeYou, you),
    ];
    let parts: Vec<_> = parts.into_iter().filter(|(_, n)| *n > 0).collect();
    if parts.is_empty() {
        return Vec::new();
    }
    let parts: Vec<_> = parts.into_iter().map(|(text, n)| part(text, n)).collect();
    let short = parts.join(" · ");
    let merged = part(T::PipeMerged, goal.cards_merged);
    vec![format!("{short} ⇢ {merged}"), short]
}

/// The milestone the goal works on: the first that is not merged yet, else the last one.
fn milestone(goal: &GoalRow) -> Option<String> {
    let mut rows = goal.milestones.iter().filter(|m| m.total > 0);
    let row = rows.find(|m| m.merged < m.total);
    let row = row.or_else(|| goal.milestones.iter().rfind(|m| m.total > 0))?;
    let name = row.milestone.as_str();
    Some(format!("{name} {}/{}", row.merged, row.total))
}

/// Only what the row and its landing entry say, never a guess at the cause.
fn goal_states(goal: &GoalRow, snapshot: &Snapshot) -> Vec<&'static str> {
    use GoalPhase::*;
    let l = snapshot.modes.locale;
    let mut states = vec![match goal.phase {
        Intake => T::GoalIntake.text(l),
        Questioning => T::GoalAsking.text(l),
        Blueprint => T::GoalBlueprint.text(l),
        Preparing => T::GoalPreparing.text(l),
        PrepFailed => T::GoalPrepFailed.text(l),
        Planning => T::GoalPlanning.text(l),
        Launching => T::GoalLaunching.text(l),
        Running => T::CardRunning.text(l),
        Briefing => T::GoalBriefing.text(l),
        Landed => T::GoalLanded.text(l),
        Done => T::GoalDone.text(l),
        SeedOnly => T::GoalSeed.text(l),
        Cancelled => T::GoalCancelled.text(l),
        _ => T::StageUnknown.text(l),
    }];
    if goal.interrupted {
        states.push(T::GoalInterrupted.text(l));
    }
    let todo = &snapshot.todo;
    let lands = |item: &&TodoItem| {
        item.kind == TodoKind::LandingPending
            && item
                .target
                .as_ref()
                .is_some_and(|t| t.kind == Kind::Goal && t.id == goal.goal_id)
    };
    if todo.decide_now.iter().chain(&todo.fyi).any(|i| lands(&i)) {
        states.push(T::GoalLands.text(l));
    }
    states
}

pub(super) fn duration(l: Locale, seconds: f64) -> String {
    let minutes = (seconds.max(0.) / 60.) as u64;
    let (d, h, m) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    let text = match (d, h, m) {
        (0, 0, 0) => T::TimeShort,
        (0, 0, _) => T::TimeMinutes,
        (0, ..) => T::TimeHours,
        _ => T::TimeDays,
    };
    let [d, h, m] = [d, h, m].map(|n| n.to_string());
    text.fill(l, &[("d", &d), ("h", &h), ("m", &m)])
}

/// A range of minutes. `None` before there is a record on this computer.
pub(super) fn minutes(eta: &EtaEstimate) -> Option<String> {
    let minutes = |s: u64| s.div_ceil(60).max(1);
    Some(match (eta.min_s, eta.max_s) {
        (Some(min), Some(max)) if minutes(min) < minutes(max) => {
            format!("{}~{}", minutes(min), minutes(max))
        }
        (Some(s), _) | (_, Some(s)) => format!("~{}", minutes(s)),
        (None, None) => return None,
    })
}

/// How long the rest of some work takes, and why it takes longer than that. `None` where the
/// engine says neither: then nothing is claimed.
pub(super) fn left(l: Locale, eta: &EtaEstimate) -> Option<String> {
    let time = minutes(eta).map(|m| T::TimeLeft.fill(l, &[("m", &m)]));
    let late = eta.overrun_reason.as_ref().map(|why| notice(l, why));
    let parts: Vec<String> = time.into_iter().chain(late).collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// A missing value is named as missing. An old observation keeps its age beside it.
fn limit(l: Locale, rows: &[LimitRow], row: &LimitRow, now: f64) -> (String, String) {
    let percent = |used: f64| format!("{used:.0}");
    let used = match (row.knowledge, row.used_pct) {
        (QuotaKnowledge::Exact, Some(used)) => T::UsedExact.fill(l, &[("n", &percent(used))]),
        (QuotaKnowledge::LowerBound, Some(used)) => {
            T::UsedAtLeast.fill(l, &[("n", &percent(used))])
        }
        _ => T::UsedUnknown.text(l).into(),
    };
    let window = row
        .window
        .as_deref()
        .map_or_else(|| T::WindowUnknown.text(l).into(), |w| facts::window(l, w));
    let resets = match row.resets_at {
        Some(at) if at > now => T::ResetsIn.fill(l, &[("time", &duration(l, at - now))]),
        Some(_) => T::ResetPast.text(l).into(),
        None => T::ResetUnknown.text(l).into(),
    };
    let seen = match row.observed_at {
        Some(at) => T::SeenAgo.fill(l, &[("time", &duration(l, now - at))]),
        None => T::NeverSeen.text(l).into(),
    };
    (
        facts::account(rows, row),
        format!("{window} · {used} · {resets} · {seen}"),
    )
}

fn place_constraints(board: &mut Board, snapshot: &Snapshot, engine_blocked: bool) {
    // Surface admission failures even when there are also pending decisions.
    // A pause or full stop retains the first row. Host capacity and worker
    // usage are independent; a large process alone is not a blocker.
    let l = snapshot.modes.locale;
    let mut seen = HashSet::new();
    let mut places = Vec::new();
    let mut resources: HashMap<&str, usize> = HashMap::new();
    let mut rows: Vec<_> = snapshot.places.iter().collect();
    rows.sort_by_key(|p| p.blocked_reason.is_none());
    for p in rows {
        let local = p.kind == "local";
        let name = if local {
            T::PlaceHere.text(l).to_owned()
        } else {
            plain(&p.place)
        };
        let blocked = p.blocked_reason.as_ref();
        if let Some(reason) = blocked
            && seen.insert((p.place.as_str(), reason.key))
        {
            places.push(format!(
                "{name} · {}",
                notice(snapshot.modes.locale, reason)
            ));
        }
        let stale = blocked.is_some_and(|r| r.key == MessageKey::PlaceBlockedStaleSample);
        let read = p.free_gib.is_some_and(|g| g.is_finite() && g >= 0.);
        let normal = !stale && read && p.pressure.as_deref() == Some("normal");
        let note = if stale {
            T::MemStale.text(l).into()
        } else {
            host_memory(l, p.free_gib, p.pressure.as_deref())
        };
        if let Some(&index) = resources.get(p.place.as_str()) {
            let previous = &mut board.resources[index];
            previous.normal &= normal;
            if previous.note != note {
                previous.note = T::MemDiffers.text(l).into();
            }
        } else {
            resources.insert(&p.place, board.resources.len());
            board.resources.push(Resource {
                name,
                local,
                used_gib: None,
                note,
                normal,
            });
        }
    }
    let first = usize::from(engine_blocked);
    board.blockers.splice(first..first, places);
}

/// Whether the last reading of this place says that its memory runs short.
fn presses(place: &PlaceRow) -> bool {
    let blocked = place.blocked_reason.as_ref().map(|why| why.key);
    blocked == Some(MessageKey::PlaceBlockedMemory)
        || blocked != Some(MessageKey::PlaceBlockedStaleSample)
            && matches!(
                place.pressure.as_deref(),
                Some("warning" | "warn" | "critical")
            )
}

fn host_memory(l: Locale, free_gib: Option<f64>, pressure: Option<&str>) -> String {
    let free = |size: String| T::MemFree.fill(l, &[("size", &size)]);
    let mut note = match free_gib.filter(|g| g.is_finite() && *g >= 0.) {
        Some(g) if g > 0. && g < 0.1 => free(format!("{:.1} MiB", g * 1024.)),
        Some(g) => free(format!("{g:.1} GiB")),
        None => T::MemFreeUnknown.text(l).into(),
    };
    if let Some(level) = pressure {
        let level = match level {
            "normal" => T::PressureNormal.text(l),
            "warning" | "warn" => T::PressureWarn.text(l),
            "critical" => T::PressureCritical.text(l),
            value => value,
        };
        note.push_str(&format!(" · {}", plain(level)));
    }
    note
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_mock::MockEngine;

    #[test]
    fn only_idle_uses_the_time_since_the_last_activity() {
        let mock = MockEngine::load("home_running").unwrap();
        let mut card = mock
            .state()
            .cards
            .iter()
            .find(|c| c.state == CardState::Running && c.activity.is_some())
            .unwrap()
            .clone();
        for (verb, elapsed, expected) in [
            (ActivityVerb::Idle, Some(340), "응답 기다림 · 65초"),
            (ActivityVerb::Idle, None, "응답 기다림 · 65초"),
            (ActivityVerb::Compacting, Some(340), "문맥 정리 · 340초"),
            (ActivityVerb::Compacting, None, "문맥 정리"),
            (ActivityVerb::Reading, Some(340), "읽기 · 340초"),
        ] {
            let line = card.activity.as_mut().unwrap();
            line.verb = verb;
            line.idle_s = 65;
            card.elapsed_s = elapsed;
            let row = job(Locale::Ko, &card).unwrap();
            assert_eq!(row.detail, expected);
            assert!(!row.issue);
        }
        card.activity.as_mut().unwrap().verb = ActivityVerb::Idle;
        card.state = CardState::Checking;
        assert_eq!(job(Locale::Ko, &card).unwrap().detail, "검사 중 · 340초");
    }

    #[test]
    fn a_goal_that_waits_for_an_account_says_so_in_its_title() {
        let mock = MockEngine::load("home_running").unwrap();
        let snapshot = mock.state();
        let mut item = snapshot.todo.decide_now[0].clone();
        item.kind = TodoKind::Phase0Waiting;
        item.package = None;
        item.title = MessageRef {
            key: MessageKey::TodoPhase0WaitingTitle,
            args: Default::default(),
            text_args: Default::default(),
        };
        assert_eq!(decision(&item, snapshot).title, "초기 설계 확인");

        let mut mock = MockEngine::load("s0_no_route_waits").unwrap();
        mock.advance(10.0).unwrap();
        for (locale, title, detail) in [
            (
                Locale::Ko,
                "쓸 수 있는 AI가 없어 기다리는 중",
                "G1 · claude · 기본 모델 · high: 사용 한도 소진 · agy-plan: 로그인 필요",
            ),
            (
                Locale::En,
                "Waiting for an available AI",
                "G1 · claude · main model · high: Usage limit reached · agy-plan: Sign-in required",
            ),
        ] {
            let mut snapshot = mock.state().clone();
            snapshot.modes.locale = locale;
            let wait = snapshot.phase0[0].waiting.as_mut().unwrap();
            wait.skipped[0].offering_id = "claude.claude_plan.default.high".into();
            let item = &snapshot.todo.decide_now[0];
            let row = decision(item, &snapshot);
            assert_eq!((row.title.as_str(), row.detail.as_str()), (title, detail));
        }
    }

    #[test]
    fn the_newest_running_goal_comes_first_on_the_home() {
        let mock = MockEngine::load("home_running").unwrap();
        let mut snapshot = mock.state().clone();
        let goal = snapshot.goals[0].clone();
        let row = |id: &str, phase| GoalRow {
            goal_id: id.into(),
            repo_id: format!("R-{id}"),
            phase,
            ..goal.clone()
        };
        snapshot.goals = vec![
            row("G1", GoalPhase::Done),
            row("G2", GoalPhase::Running),
            row("G3", GoalPhase::Cancelled),
            row("G4", GoalPhase::Blueprint),
        ];
        let board = project(&snapshot);
        let ids = board.goals.iter().map(|g| &g.title[..2]);
        assert_eq!(ids.collect::<Vec<_>>(), ["G4", "G2", "G3", "G1"]);
        // The id of a repository is no name of a project.
        assert_eq!(board.project, "");
    }

    /// The row has no action of its own (§23.1), so its page says how to get a route.
    #[test]
    fn a_missing_route_says_how_to_log_in() {
        let mock = MockEngine::load("home_running").unwrap();
        let mut row = mock.state().todo.decide_now[0].clone();
        row.kind = TodoKind::CredentialMissing;
        row.target = None;
        let says =
            |row: &TodoItem| decision(row, mock.state()).detail == T::NoRouteLogin.text(Locale::Ko);
        assert!(says(&row));
        // One about a single CLI names it and the command for it.
        for (harness, title, detail) in [
            ("claude", "계정 연결 확인", "claude auth login"),
            ("codex", "계정 연결 확인", "orch login codex"),
        ] {
            let mut recheck = row.clone();
            let mut act = recheck.actions[0].clone();
            act.params = vec![orch_contract::ParamSpec {
                name: "harness".into(),
                r#type: "choice".into(),
                required: true,
                max_len: None,
                choices: vec![orch_contract::ChoiceOption {
                    value: harness.into(),
                    label: act.label.clone(),
                }],
            }];
            recheck.actions = vec![act];
            let shown = decision(&recheck, mock.state());
            assert!(shown.title.starts_with(title), "{}", shown.title);
            assert!(shown.detail.ends_with(detail), "{}", shown.detail);
        }
        // One that names an account keeps its name.
        row.target = mock.state().todo.decide_now[0].target.clone();
        assert!(!says(&row));
    }

    /// The rows and the blockers of `home_running` with this reason on a card in this state.
    fn with_reason(state: CardState, object: Option<&str>, origin: TextOrigin) -> (Board, usize) {
        let mock = MockEngine::load("home_running").unwrap();
        let mut snapshot = mock.state().clone();
        let mut line = snapshot
            .cards
            .iter()
            .find_map(|c| c.activity.clone())
            .unwrap();
        line.verb = ActivityVerb::Idle;
        line.stage = None;
        line.object = object.map(|text| orch_contract::DisplayText::new(text, origin));
        let card = snapshot
            .cards
            .iter_mut()
            .find(|c| c.card_id == "C00017")
            .unwrap();
        card.state = state;
        card.hold = None;
        card.elapsed_s = None;
        card.activity = Some(line);
        let decisions = snapshot.todo.decide_now.len();
        (project(&snapshot), decisions)
    }

    fn detail(board: &Board) -> &str {
        let row = board.jobs.iter().find(|j| j.id == "C00017").unwrap();
        &row.detail
    }

    #[test]
    fn a_card_that_does_not_move_says_its_state_and_then_the_reason() {
        use CardState::*;
        let engine = TextOrigin::Engine;
        let ko = |text: T| text.text(Locale::Ko);
        for (state, code, action, why) in [
            (Ready, "environment:no_route", "준비됨", T::StallNoRoute),
            (Waiting, "order:goal_not_active", "대기", T::StallGoal),
            (Waiting, "order:something_new", "대기", T::StallOrder),
            (Held, "implementation:held_strikes", "보류", T::HeldStrikes),
            (Stopped, "person:stopped", "정지", T::WhyHuman),
            (Judging, "environment:no_route", "판정 중", T::StallNoRoute),
            (
                Judging,
                "environment:admission",
                "판정 중",
                T::StallAdmission,
            ),
            (Ready, "environment:lease_lost", "준비됨", T::StallLease),
            (Queued, "environment:lease_lost", "병합 대기", T::StallLease),
            (Queued, "person:paused", "병합 대기", T::StallPaused),
        ] {
            let (board, decisions) = with_reason(state, Some(code), engine);
            assert_eq!(detail(&board), format!("{action} · {}", ko(why)));
            // It is no decision, and a card that only waits is no blocker.
            assert_eq!(board.asks(), decisions);
            let (before, _) = with_reason(state, None, engine);
            assert_eq!(board.blockers.len(), before.blockers.len(), "{code}");
        }
    }

    #[test]
    fn a_decision_names_the_skipped_card_and_not_a_workers_report() {
        let mock = MockEngine::load("home_running").unwrap();
        let mut snapshot = mock.state().clone();
        let mut line = snapshot
            .cards
            .iter()
            .find_map(|c| c.activity.clone())
            .unwrap();
        let mut item = snapshot.todo.decide_now[0].clone();
        item.target = Some(orch_contract::TargetRef {
            kind: Kind::Card,
            id: "C00014".into(),
        });
        let mut why = |code: &str| {
            line.object = Some(orch_contract::DisplayText::new(code, TextOrigin::Engine));
            let card = snapshot
                .cards
                .iter_mut()
                .find(|c| c.card_id == "C00014")
                .unwrap();
            card.hold.as_mut().unwrap().hold_kind = orch_contract::HoldKind::Blocked;
            card.activity = Some(line.clone());
            let shown = decision(&item, &snapshot);
            let field = shown.fields.iter().find(|(name, _)| *name == "보류 원인");
            field.unwrap().1.clone()
        };
        let skipped = why("card:dependency_skipped C00017");
        let text = T::StallSkipped.text(Locale::Ko);
        assert!(skipped.starts_with(&format!("{text}: C00017")), "{skipped}");
        for code in ["card:held_blocked", "card:dependency_skipped"] {
            assert_eq!(why(code), "작업자가 진행할 수 없는 상태를 보고했습니다.");
        }
    }

    #[test]
    fn a_row_without_a_reason_of_the_engine_is_as_before() {
        use CardState::*;
        let (engine, worker) = (TextOrigin::Engine, TextOrigin::Worker);
        for (state, object, origin, expected) in [
            (Waiting, None, engine, "대기"),
            (Waiting, Some("order:goal_not_active"), worker, "대기"),
            (Waiting, Some("order:next_step"), engine, "대기"),
            (Waiting, Some("no code"), engine, "대기"),
            (
                WaitingEnv,
                Some("environment:waiting_env"),
                engine,
                "환경 대기",
            ),
            (
                Running,
                Some("environment:no_route"),
                engine,
                "응답 기다림 · 0초",
            ),
        ] {
            let (board, _) = with_reason(state, object, origin);
            assert_eq!(detail(&board), expected, "{object:?}");
        }
    }

    #[test]
    fn a_reported_shell_command_is_distinct_from_unspecified_activity() {
        let mock = MockEngine::load("package_auto_logged").unwrap();
        let mut card = mock
            .state()
            .cards
            .iter()
            .find(|c| {
                c.activity
                    .as_ref()
                    .is_some_and(|line| line.verb == ActivityVerb::Running)
            })
            .unwrap()
            .clone();
        card.elapsed_s = Some(300);
        assert_eq!(job(Locale::Ko, &card).unwrap().detail, "명령 · 300초");
        card.activity = None;
        assert_eq!(job(Locale::Ko, &card).unwrap().detail, "실행 중 · 300초");
    }

    #[test]
    fn snapshot_preserves_decisions_and_proof_without_guessing_rss() {
        let mock = MockEngine::load("home_running").unwrap();
        let board = project(mock.state());
        assert_eq!(board.asks(), mock.state().todo.decide_now.len());
        assert!(board.jobs.iter().any(|j| j.stage == 4));
        assert_eq!(board.resources[0].used_gib, None);
        assert!(board.resources[0].note.contains("182.0 GiB"));
        assert!(!board.blockers.is_empty());
        assert_eq!(board.running, Some(4));
        assert_eq!(board.jobs.len(), 10);
        assert_eq!((board.goals[0].merged, board.goals[0].total), (1, 12));
        assert!(board.decisions.iter().any(|d| {
            d.fields
                .iter()
                .any(|(k, v)| *k == "요청" && v.contains("leaflet"))
        }));
    }

    #[test]
    fn scoped_stop_does_not_stop_other_cards_or_accept_control_text() {
        let mock = MockEngine::load("home_stopped").unwrap();
        let mut snap = mock.state().clone();
        snap.cards[0].title.text = "표시\x1b\u{9b}\r\n\u{202e}\u{200f}\u{e0001}문자".into();
        let board = project(&snap);
        assert!(!board.stopped);
        assert_eq!(board.blockers.len(), 1);
        assert!(board.blockers[0].contains("C00024 · 정지 해제 검토"));
        assert!(board.blockers[0].contains("결정 1번"));
        assert!(board.jobs.iter().any(|row| row.title == "표시문자"));
        assert!(board.jobs.iter().any(|row| row.issue));
        snap.engine.stops[0].scope = "all".into();
        assert!(project(&snap).stopped);
    }

    #[test]
    fn package_and_hold_requests_share_their_card_row_and_keep_decision_order() {
        let mock = MockEngine::load("home_running").unwrap();
        let board = project(mock.state());
        assert_eq!(board.blockers.len(), 3);
        for (i, id) in ["C00019", "C00014", "C00017"].iter().enumerate() {
            let row = &board.blockers[i];
            assert!(row.starts_with(id), "{row}");
            assert!(row.contains(&format!("결정 {}번", i + 1)));
        }
        assert!(board.blockers[2].contains("패키지 추가 요청 · npm · leaflet"));
        // The words of the engine, which names what the card waits for.
        assert!(board.blockers[2].contains("실행 환경 준비 대기 중"));
        assert!(
            board.decisions[2]
                .fields
                .iter()
                .any(|(label, _)| *label == "관련 카드")
        );
    }

    #[test]
    fn package_worker_text_is_display_only_and_keeps_the_typed_ecosystem() {
        let mock = MockEngine::load("home_running").unwrap();
        let mut request = mock
            .state()
            .todo
            .decide_now
            .iter()
            .find(|item| item.kind == TodoKind::PackageRequest)
            .unwrap()
            .clone();
        request.title.text_args.insert(
            "package".into(),
            orch_contract::DisplayText::new("lib\u{202e}x\x07@^2 · C99999", TextOrigin::Worker),
        );
        let cases = [
            (Ecosystem::Pypi, "PyPI", PackageChange::Add, "추가"),
            (Ecosystem::Npm, "npm", PackageChange::Upgrade, "버전 올림"),
            (
                Ecosystem::Crates,
                "crates.io",
                PackageChange::Remove,
                "제거",
            ),
            (Ecosystem::Go, "Go", PackageChange::Add, "추가"),
            (
                Ecosystem::System,
                "시스템",
                PackageChange::Upgrade,
                "버전 올림",
            ),
        ];
        assert_eq!(cases.len(), Ecosystem::ALL.len());
        for (ecosystem, label, change, verb) in cases {
            let package = request.package.as_mut().unwrap();
            package.ecosystem = ecosystem;
            package.change = change;
            let row = decision(&request, mock.state());
            assert_eq!(
                row.title,
                format!("패키지 {verb} 요청 · {label} · libx@^2 · C99999")
            );
            assert_eq!(row.subject, "C00017");
            assert_eq!(
                row.identity,
                Some((request.item_id.clone(), request.version))
            );
            assert!(
                row.fields
                    .iter()
                    .any(|(k, v)| *k == "요청" && v.contains(label))
            );
        }
        request.title.text_args.get_mut("package").unwrap().origin = TextOrigin::Human;
        let row = decision(&request, mock.state());
        assert_eq!(row.title, "패키지 버전 올림 요청 · 시스템 · leaflet");
        assert_eq!(row.subject, "C00017");
    }

    #[test]
    fn auto_keeps_system_requests_visible_and_installed_packages_out_of_decisions() {
        let mut mock = MockEngine::load("package_auto_logged").unwrap();
        mock.advance(12.).unwrap();
        let board = project(mock.state());
        assert_eq!(mock.state().todo.fyi.len(), 1);
        assert_eq!((board.asks(), board.decisions.len()), (1, 2));
        assert!(board.decisions[1].fyi);
        assert_eq!(
            board.decisions[0].title,
            "패키지 추가 요청 · 시스템 · libomp"
        );
        assert_eq!(board.decisions[0].subject, "C00015");
    }

    #[test]
    fn localized_flags_keep_untrusted_arguments_and_blocker_reasons() {
        use orch_contract::{DisplayText, Locale, MessageRef, OneWayFlag, OneWayKind, Scalar};
        let mut snap = MockEngine::load("home_running").unwrap().state().clone();
        let mut field = DisplayText::new("{field_to}", TextOrigin::Worker);
        field.text.push('\u{202e}');
        field.truncated = true;
        let item = &mut snap.todo.decide_now[0];
        item.one_way = vec![OneWayFlag {
            kind: OneWayKind::DataFormat,
            paths: vec!["file".into()],
            why: MessageRef {
                key: MessageKey::OneWayDataFormatWhy,
                args: Default::default(),
                text_args: [
                    ("field_from".into(), field),
                    (
                        "field_to".into(),
                        DisplayText::new("next", TextOrigin::Human),
                    ),
                ]
                .into(),
            },
            undo: MessageRef {
                key: MessageKey::OneWayDataFormatUndo,
                args: [("cards".into(), Scalar::Int(7))].into(),
                text_args: Default::default(),
            },
            judge_note: None,
            approval: None,
            paths_left_out: Some(3),
        }];
        snap.places[0].blocked_reason = Some(MessageRef {
            key: MessageKey::PlaceBlockedLimit,
            args: Default::default(),
            text_args: Default::default(),
        });
        for (locale, why, undo, reason) in [
            (Locale::Ko, "저장 필드", "7장", "사용 한도 소진"),
            (Locale::En, "stored field", "7", "Usage limit reached"),
        ] {
            snap.modes.locale = locale;
            let d = decision(&snap.todo.decide_now[0], &snap);
            assert_eq!(d.fields[0].1, "file · … +3");
            let risk = &d.fields[1].1;
            assert!(
                risk.contains(why) && risk.contains("{field_to}") && risk.contains("next"),
                "{risk}"
            );
            assert!(risk.contains(i18n::source_label(locale, TextOrigin::Worker)));
            assert!(risk.contains(i18n::source_label(locale, TextOrigin::Human)));
            assert!(risk.contains('…') && !risk.contains('\u{202e}'));
            assert!(d.fields[2].1.contains(undo), "{:?}", d.fields);
            assert!(project(&snap).blockers.iter().any(|s| s.ends_with(reason)));
        }
    }

    #[test]
    fn independent_host_card_and_decision_problems_are_never_joined_by_text() {
        let mock = MockEngine::load("home_running").unwrap();
        let mut snap = mock.state().clone();
        let mut request = snap.todo.decide_now[0].clone();
        request.target = None;
        request.item_id = "other:C00014".into();
        request.title.text_args.get_mut("lineage").unwrap().text = "C00014".into();
        snap.todo.decide_now = vec![request];
        let mut reason = snap.todo.decide_now[0].title.clone();
        reason.key = MessageKey::PlaceBlockedMemory;
        reason.args.clear();
        reason.text_args.clear();
        snap.places[0].blocked_reason = Some(reason);
        let board = project(&snap);
        // One unbound request, three issue cards and a host constraint.
        assert_eq!(board.blockers.len(), 5);
        assert!(board.blockers.iter().any(|row| row == "C00014 · 보류"));
        assert!(
            board
                .blockers
                .iter()
                .any(|row| row == "이 컴퓨터 · 메모리 부족")
        );
    }

    #[test]
    fn multiple_decisions_on_one_card_remain_individually_reviewable() {
        let mock = MockEngine::load("home_stopped").unwrap();
        let mut snap = mock.state().clone();
        let mut request = snap.todo.decide_now[0].clone();
        request.kind = TodoKind::OneWayReview;
        request.item_id = "one_way_review:C00024".into();
        snap.todo.decide_now.push(request);
        let board = project(&snap);
        assert_eq!(board.decisions.len(), 2);
        assert_eq!(board.blockers.len(), 1);
        assert!(board.blockers[0].contains("결정 1번"));
        assert!(board.blockers[0].contains("결정 2번"));
    }

    #[test]
    fn one_cause_that_keeps_several_cards_is_one_blocker() {
        let mock = MockEngine::load("home_running").unwrap();
        let mut snap = mock.state().clone();
        snap.todo.decide_now.clear();
        snap.cards.truncate(3);
        let mut line = mock
            .state()
            .cards
            .iter()
            .find_map(|c| c.activity.clone())
            .unwrap();
        line.stage = None;
        let mut blockers = |codes: [&str; 3], snap: &mut Snapshot| {
            for (card, code) in snap.cards.iter_mut().zip(codes) {
                (card.state, card.hold) = (CardState::Ready, None);
                line.object = Some(orch_contract::DisplayText::new(code, TextOrigin::Engine));
                card.activity = Some(line.clone());
            }
            project(snap).blockers
        };
        let ids: Vec<_> = snap.cards.iter().map(|c| c.card_id.clone()).collect();
        let (route, admission) = ("environment:no_route", "environment:admission");
        let no_route = T::StallNoRoute.text(Locale::Ko);
        assert_eq!(
            blockers([route, "order:worker_limit", route], &mut snap),
            [format!("{no_route} · {}, {}", ids[0], ids[2])]
        );
        // These go on by themselves, or when the person lets them.
        let turns = ["order:next_step", "order:worker_limit", "person:paused"];
        assert!(blockers(turns, &mut snap).is_empty());
        // The row of the place says it already.
        assert_eq!(blockers([admission; 3], &mut snap).len(), 1);
        snap.places[0].blocked_reason = Some(MessageRef {
            key: MessageKey::PlaceBlockedMemory,
            args: Default::default(),
            text_args: Default::default(),
        });
        assert_eq!(
            blockers([admission; 3], &mut snap),
            ["이 컴퓨터 · 메모리 부족"]
        );
    }

    #[test]
    fn a_stop_without_a_card_is_named_in_words() {
        let mock = MockEngine::load("home_stopped").unwrap();
        let mut snap = mock.state().clone();
        for (scope, target, name) in [
            ("vendor", "google", "회사 Google"),
            ("offering", "claude-plan", "실행 경로 claude-plan"),
            (
                "offering",
                "claude.claude_plan.default.high",
                "실행 경로 claude · 기본 모델 · high",
            ),
            ("repo", "R1", "저장소 R1"),
            ("card", "C00077", "C00077"),
        ] {
            let item = &mut snap.todo.decide_now[0];
            item.item_id = format!("resume_scope:{target}");
            item.target = None;
            snap.engine.stops[0].scope = scope.into();
            snap.engine.stops[0].targets = vec![target.into()];
            let board = project(&snap);
            let row = &board.decisions[0];
            assert_eq!((&*row.detail, &*row.subject), (name, name));
            assert!(board.blockers[0].starts_with(&format!("{name} · 정지 해제 검토")));
        }
        for (kind, title) in [
            (TodoKind::ResumeAll, "전체 정지 해제"),
            (TodoKind::ResumePause, "일시정지 해제"),
        ] {
            let item = &mut snap.todo.decide_now[0];
            (item.kind, item.item_id) = (kind, format!("{}:all", kind.as_str()));
            let row = decision(item, mock.state());
            assert_eq!((&*row.detail, &*row.subject), ("", title));
        }
    }

    #[test]
    fn a_route_reads_as_its_cli_its_model_and_its_effort() {
        let plan = "claude.claude_plan.default.high";
        let key = "claude.anthropic_api.default.high";
        let other = "claude.claude_plan.alt_tier.high";
        for (id, among, shown) in [
            (plan, &[plan, other][..], "claude · 기본 모델 · high"),
            (other, &[plan, other], "claude · 보조 모델 · high"),
            // Only what pays for them tells these two apart.
            (
                plan,
                &[plan, key],
                "claude · claude_plan · 기본 모델 · high",
            ),
            (
                key,
                &[plan, key],
                "claude · anthropic_api · 기본 모델 · high",
            ),
            // An alias that the person made is the person's word.
            (
                "codex.codex_chatgpt.writer.high",
                &[],
                "codex · writer · high",
            ),
            ("claude-plan", &[plan], "claude-plan"),
            ("a.b.c.d.e", &[], "a.b.c.d.e"),
        ] {
            assert_eq!(route(Locale::Ko, id, among), shown);
        }
        let named = format!("claude · main model · high ({plan})");
        assert_eq!(route_and_id(Locale::En, plan), named);
        assert_eq!(route_and_id(Locale::En, "claude-plan"), "claude-plan");
    }

    #[test]
    fn a_message_names_a_check_and_a_finding_in_words() {
        let said = |key, args: &[(&str, Scalar)]| {
            let args = args
                .iter()
                .map(|(name, value)| ((*name).into(), value.clone()));
            let message = MessageRef {
                key,
                args: args.collect(),
                text_args: Default::default(),
            };
            notice(Locale::Ko, &message)
        };
        for (id, name) in [
            ("nonexec", T::ChangedFiles.text(Locale::Ko)),
            ("red_check", T::FailsFirst.text(Locale::Ko)),
            ("proof", T::Proofs.text(Locale::Ko)),
            ("recheck", T::CheckRecheck.text(Locale::Ko)),
            ("pin", T::CheckPin.text(Locale::Ko)),
            // A check of the person's own plan keeps its name.
            ("smoke", "smoke"),
        ] {
            let id = ("check_id", Scalar::Str(id.into()));
            assert_eq!(
                said(MessageKey::PrepareDetailCheckFailed, &[id]),
                format!("검사에 실패했어요: {name}")
            );
        }
        // The kinds that a judge can give (`FINDING_KINDS` of the engine), and a new one.
        for (kind, name) in [
            ("spec", T::FindingSpec.text(Locale::Ko)),
            ("edge_case", T::FindingEdgeCase.text(Locale::Ko)),
            ("regression", T::FindingRegression.text(Locale::Ko)),
            ("security", T::FindingSecurity.text(Locale::Ko)),
            ("test_manipulation", T::FindingTests.text(Locale::Ko)),
            ("secret", T::FindingSecret.text(Locale::Ko)),
            ("symptom_patch", T::FindingSymptom.text(Locale::Ko)),
            ("other_kind", "other_kind"),
        ] {
            let args = [
                ("finding", Scalar::Str(kind.into())),
                ("times", Scalar::Int(2)),
            ];
            assert_eq!(
                said(MessageKey::DiagnosisSameGateVerdict, &args),
                format!("판정에서 같은 지적 2회 · {name}")
            );
        }
    }

    #[test]
    fn a_row_shows_no_id_that_only_the_engine_knows() {
        let plain_message = |key| MessageRef {
            key,
            args: Default::default(),
            text_args: Default::default(),
        };
        let mock = MockEngine::load("home_running").unwrap();
        let mut snap = mock.state().clone();
        let mut row = snap.todo.fyi[0].clone();
        (row.kind, row.item_id) = (TodoKind::SkillsConfirm, "skills_confirm:scan".into());
        row.target = None;
        let shown = decision(&row, &snap);
        assert_eq!((&*shown.detail, &shown.subject), ("", &shown.title));
        // A route that went off says why. Its title has the route.
        (row.kind, row.item_id) = (TodoKind::OfferingOff, "offering_off:claude-build".into());
        row.route_off = Some(RouteSkip {
            offering_id: "claude-build".into(),
            reason: plain_message(MessageKey::RouteSkipLoginNeeded),
        });
        assert_eq!(decision(&row, &snap).detail, "로그인 필요");
        row.route_off = None;
        for (kind, id) in [(Kind::Briefing, "B1"), (Kind::Repo, "R1")] {
            row.target = Some(TargetRef {
                kind,
                id: id.into(),
            });
            assert_eq!(decision(&row, &snap).detail, "");
            snap.todo.decide_now = vec![row.clone()];
            let blockers = project(&snap).blockers;
            assert!(blockers.iter().all(|b| !b.contains(id)), "{blockers:?}");
        }
        // The goal is on the screen by its id.
        row.target = Some(TargetRef {
            kind: Kind::Goal,
            id: "G3".into(),
        });
        assert_eq!(decision(&row, &snap).detail, "G3");
    }

    #[test]
    fn a_row_that_names_no_target_says_in_its_title_what_it_is_about() {
        let mock = MockEngine::load("home_notices").unwrap();
        let snap = mock.state();
        let row = |kind| snap.todo.decide_now.iter().find(|row| row.kind == kind);
        let mut row = row(TodoKind::CliStopped).unwrap().clone();
        let shown = decision(&row, snap);
        let title = "agy 실행 중단";
        assert_eq!((&*shown.title, &*shown.subject), (title, title));
        (row.kind, row.item_id) = (TodoKind::TokenAge, "token_age:claude-setup-token".into());
        row.title = MessageRef {
            key: MessageKey::TodoTokenAgeTitle,
            args: Default::default(),
            text_args: Default::default(),
        };
        let title = "Claude 로그인 유지용 토큰 만료일 확인 필요";
        assert_eq!(decision(&row, snap).title, title);
        // The target of this one is a repository, whose id alone says nothing.
        let mock = MockEngine::load("home_repo_changed").unwrap();
        let board = project(mock.state());
        let title = "orch 밖에서 바뀐 저장소 R1 확인";
        assert_eq!(board.decisions[0].title, title);
        let blockers = &board.blockers;
        assert!(blockers[0].starts_with(title), "{blockers:?}");
    }

    #[test]
    fn a_row_about_the_routes_already_says_why_no_card_has_one() {
        let mock = MockEngine::load("home_running").unwrap();
        let mut snap = mock.state().clone();
        let mut line = (snap.cards.iter().find_map(|c| c.activity.clone())).unwrap();
        line.stage = None;
        line.object = Some(orch_contract::DisplayText::new(
            "environment:no_route",
            TextOrigin::Engine,
        ));
        snap.cards.truncate(1);
        let card = &mut snap.cards[0];
        (card.state, card.hold, card.activity) = (CardState::Ready, None, Some(line));
        let mut row = snap.todo.decide_now[0].clone();
        row.target = None;
        let blockers = |snap: &Snapshot| project(snap).blockers.len();
        for (kind, scope, count) in [
            (TodoKind::CredentialMissing, None, 1),
            (TodoKind::AgyLogin, None, 1),
            (TodoKind::CliStopped, None, 1),
            (TodoKind::ResumeScope, Some("vendor"), 1),
            (TodoKind::ResumeScope, Some("offering"), 1),
            // Another cause.
            (TodoKind::ResumeScope, Some("card"), 2),
            (TodoKind::PackageRequest, None, 2),
        ] {
            row.kind = kind;
            snap.todo.decide_now = vec![row.clone()];
            snap.engine.stops = Vec::from_iter(scope.map(|scope| orch_contract::StopState {
                scope: scope.into(),
                targets: vec!["one".into()],
                since: snap.at,
            }));
            assert_eq!(blockers(&snap), count, "{kind:?} {scope:?}");
        }
        // A used-up limit is a cause of its own beside the login.
        row.kind = TodoKind::AgyLogin;
        (snap.todo.decide_now, snap.engine.stops) = (vec![row], Vec::new());
        snap.orchestration.roles[0]
            .skipped
            .push(orch_contract::RouteSkip {
                offering_id: "claude-build".into(),
                reason: MessageRef {
                    key: MessageKey::RouteSkipLimitExhausted,
                    args: Default::default(),
                    text_args: Default::default(),
                },
            });
        assert_eq!(blockers(&snap), 2);
    }

    #[test]
    fn global_stop_and_its_resume_request_are_one_engine_problem() {
        let mock = MockEngine::load("confirm_modal_human_only").unwrap();
        let board = project(mock.state());
        assert!(board.stopped);
        assert_eq!(board.blockers.len(), 1);
        assert!(board.blockers[0].contains("전체 정지 해제"));
    }
}
