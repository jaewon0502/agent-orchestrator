//! The light paths of DESIGN §22.4: `orch status [--json]`, `orch stop`, `orch pause` and
//! `orch resume` while a manager answers. They call `orch-client` only. They start no screen,
//! engine or model and leave the terminal mode alone (§29 boundary test 2). They never print text
//! the manager or the store supplied: ids and enum names pass a strict check.
//! What they say, and what `entry` says, comes from `messages/{ko,en}.toml`, so this file holds no
//! sentence of either language.

use orch_client::{ClientError, StatusReport, StopOutcome};
use orch_contract::text::is_terminal_safe;
use orch_contract::{
    ActionParams, ActionResponse, ActionStatus, DisplayText, EngineState, GoalPhase, Locale,
    StatusJson, StopState, TodoBrief, TodoItem, TodoKind,
};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::sync::LazyLock;

use crate::entry::worded;

pub(crate) const USAGE: &str = "orch [--mouse | --no-mouse]\norch \"<sentence>\"\norch doctor\norch login agy|codex [--home <n> | --status]\norch status [--json]\norch stop [--card <id> | --offering <id> | --vendor <name>]\norch pause\norch resume [--card <id> | --offering <id> | --vendor <name>]\norch goal list [--json]\norch goal show <goal> [--json]\norch goal cancel <goal>\norch events [-f] [--level warn|high] [--json]\norch log attempt <attempt>\norch offering enable|disable <id>\norch policy diff|apply";

/// The language of what is said before any status is read: the system's, which is also what the
/// settings start with (§32.2).
pub(crate) fn locale() -> Locale {
    static SYSTEM: LazyLock<Locale> =
        LazyLock::new(|| Locale::of_system(std::env::var("LANG").ok().as_deref()));
    *SYSTEM
}

/// The enum of the messages and the key of each in `messages/*.toml`.
macro_rules! messages {
    ($($name:ident = $key:literal,)*) => {
        /// Every message `orch` prints outside a screen.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(crate) enum Msg { $($name,)* }

        impl Msg {
            const ALL: &[Msg] = &[$(Msg::$name,)*];

            const fn key(self) -> &'static str {
                match self { $(Msg::$name => $key,)* }
            }
        }
    };
}

messages! {
    StatusUnread = "status_unread",
    StatusNotInstalled = "status_not_installed",
    StatusNotJson = "status_not_json",
    StopDone = "stop_done",
    StopAccepted = "stop_accepted",
    StopRefused = "stop_refused",
    StopUnclear = "stop_unclear",
    StopRequested = "stop_requested",
    StopAlreadyRequested = "stop_already_requested",
    StopNoFile = "stop_no_file",
    StopNothing = "stop_nothing",
    StopAgentCli = "stop_agent_cli",
    StopFailed = "stop_failed",
    ActAskStopAll = "act_ask_stop_all",
    ActAskStop = "act_ask_stop",
    ActAskPause = "act_ask_pause",
    ActAskResumeAll = "act_ask_resume_all",
    ActAskResume = "act_ask_resume",
    ActAskRelease = "act_ask_release",
    ActAskGoal = "act_ask_goal",
    ActStopped = "act_stopped",
    ActPaused = "act_paused",
    ActResumedAll = "act_resumed_all",
    ActResumed = "act_resumed",
    ActNotStopped = "act_not_stopped",
    ActNothingStopped = "act_nothing_stopped",
    ActPausedFor = "act_paused_for",
    ActReleased = "act_released",
    ActNoHold = "act_no_hold",
    ActUnknownVendor = "act_unknown_vendor",
    ActAccepted = "act_accepted",
    ActRefused = "act_refused",
    ActUnclear = "act_unclear",
    ActAgentCli = "act_agent_cli",
    ActFailed = "act_failed",
    WhyBusy = "why_busy",
    WhyOffline = "why_offline",
    WhyDenied = "why_denied",
    WhyVersion = "why_version",
    WhyOther = "why_other",
    SummaryManager = "summary_manager",
    SummaryOnline = "summary_online",
    SummaryOffline = "summary_offline",
    SummaryCounters = "summary_counters",
    SummaryStops = "summary_stops",
    SummaryNoStops = "summary_no_stops",
    SummaryPaused = "summary_paused",
    SummaryGoals = "summary_goals",
    SummaryGoal = "summary_goal",
    SummaryTodo = "summary_todo",
    SummaryItem = "summary_item",
    SummaryAbout = "summary_about",
    StateStarting = "state_starting",
    StateRunning = "state_running",
    StatePaused = "state_paused",
    StateStopped = "state_stopped",
    StateDegraded = "state_degraded",
    StateOffline = "state_offline",
    ScopeAll = "scope_all",
    ScopeCard = "scope_card",
    ScopeOffering = "scope_offering",
    ScopeVendor = "scope_vendor",
    ScopeRepo = "scope_repo",
    PhaseIntake = "phase_intake",
    PhaseQuestioning = "phase_questioning",
    PhaseBlueprint = "phase_blueprint",
    PhasePreparing = "phase_preparing",
    PhasePrepFailed = "phase_prep_failed",
    PhasePlanning = "phase_planning",
    PhaseLaunching = "phase_launching",
    PhaseRunning = "phase_running",
    PhaseBriefing = "phase_briefing",
    PhaseLanded = "phase_landed",
    PhaseDone = "phase_done",
    PhaseSeedOnly = "phase_seed_only",
    PhaseCancelled = "phase_cancelled",
    UrgencyDecideNow = "urgency_decide_now",
    UrgencyFyi = "urgency_fyi",
    TodoResumeAll = "todo_resume_all",
    TodoResumePause = "todo_resume_pause",
    TodoResumeScope = "todo_resume_scope",
    TodoOfflinePause = "todo_offline_pause",
    TodoOfflineScope = "todo_offline_scope",
    TodoRepoChanged = "todo_repo_changed",
    TodoUnhold = "todo_unhold",
    TodoPackageRequest = "todo_package_request",
    TodoOneWayReview = "todo_one_way_review",
    TodoProofFailed = "todo_proof_failed",
    TodoHillclimbDecision = "todo_hillclimb_decision",
    TodoPhase0Waiting = "todo_phase0_waiting",
    TodoPhase0Questions = "todo_phase0_questions",
    TodoPhase0NoRoute = "todo_phase0_no_route",
    TodoPrepFailed = "todo_prep_failed",
    TodoPlanFailed = "todo_plan_failed",
    TodoSe4Approval = "todo_se4_approval",
    TodoSe4Unknown = "todo_se4_unknown",
    TodoCredentialMissing = "todo_credential_missing",
    TodoCliLogin = "todo_cli_login",
    TodoTokenAge = "todo_token_age",
    TodoOfferingToken = "todo_offering_token",
    TodoNoCrossVerifier = "todo_no_cross_verifier",
    TodoBaselineBlocked = "todo_baseline_blocked",
    TodoCliStopped = "todo_cli_stopped",
    TodoControlApply = "todo_control_apply",
    TodoCommanderMassAction = "todo_commander_mass_action",
    TodoDecisionConfirm = "todo_decision_confirm",
    TodoDaemonMissing = "todo_daemon_missing",
    TodoStateRootInstructions = "todo_state_root_instructions",
    TodoM1Preview = "todo_m1_preview",
    TodoLandingPending = "todo_landing_pending",
    TodoBriefingUnread = "todo_briefing_unread",
    TodoCliRefused = "todo_cli_refused",
    TodoCliFollowed = "todo_cli_followed",
    TodoSkillsConfirm = "todo_skills_confirm",
    TodoPackageAutoInstalled = "todo_package_auto_installed",
    TodoModelPlanChanged = "todo_model_plan_changed",
    TodoLessonSuggest = "todo_lesson_suggest",
    TodoArenaResult = "todo_arena_result",
    TodoOfferingOff = "todo_offering_off",
    TodoLimitsExhausted = "todo_limits_exhausted",
    TodoPaidCredits = "todo_paid_credits",
    OpenAgentCli = "open_agent_cli",
    OpenUnanswered = "open_unanswered",
    OpenElsewhere = "open_elsewhere",
    OpenFolderRefused = "open_folder_refused",
    OpenNoCommit = "open_no_commit",
    OpenNoBranch = "open_no_branch",
    OpenNoCli = "open_no_cli",
    OpenNoLogin = "open_no_login",
    OpenAllLeftOut = "open_all_left_out",
    OpenNoGit = "open_no_git",
    OpenNoPython = "open_no_python",
    OpenUpgrade = "open_upgrade",
    OpenFound = "open_found",
    OpenChecking = "open_checking",
    OpenNew = "open_new",
    OpenAdd = "open_add",
    OpenFoundMore = "open_found_more",
    OpenKeptOut = "open_kept_out",
    OpenAdded = "open_added",
    OpenNotAdded = "open_not_added",
    LoginAgy = "login_agy",
    LoginCodex = "login_codex",
    LoginBusy = "login_busy",
    LoginBack = "login_back",
    LoginAgentCli = "login_agent_cli",
    LoginUnusedHome = "login_unused_home",
    LoginHome = "login_home",
    OpenStopped = "open_stopped",
    OpenCancelled = "open_cancelled",
    OpenLeftLogin = "open_left_login",
    OpenNotPinned = "open_not_pinned",
    PinNotFound = "pin_not_found",
    PinUnusable = "pin_unusable",
    PinUntested = "pin_untested",
    PinIo = "pin_io",
    OpenRoot = "open_root",
    OpenControl = "open_control",
    OpenFailed = "open_failed",
    OpenStarting = "open_starting",
    OpenUnfinished = "open_unfinished",
    OpenNotStarted = "open_not_started",
    OpenResumed = "open_resumed",
    OpenStillPaused = "open_still_paused",
    OpenResumeUnknown = "open_resume_unknown",
    OpenScreen = "open_screen",
    LeaveAsk = "leave_ask",
    LeavePaused = "leave_paused",
    LeaveBackground = "leave_background",
    LeaveUnclear = "leave_unclear",
    LeaveAskPaused = "leave_ask_paused",
    LeaveStillPaused = "leave_still_paused",
    LeaveUnknown = "leave_unknown",
    SayUnknown = "say_unknown",
    SayNoTerminal = "say_no_terminal",
    SayNotReady = "say_not_ready",
    SayNeedsGit = "say_needs_git",
    SayNoManager = "say_no_manager",
    SayTaken = "say_taken",
    SayNotSent = "say_not_sent",
    SayBadText = "say_bad_text",
    SayFailed = "say_failed",
    LoginOk = "login_ok",
    LoginMissing = "login_missing",
    LoginNotNeeded = "login_not_needed",
    LoginUnknown = "login_unknown",
    LevelHigh = "level_high",
    LevelWarn = "level_warn",
    LevelInfo = "level_info",
    DoctorCli = "doctor_cli",
    DoctorClear = "doctor_clear",
    DoctorFinding = "doctor_finding",
    DoctorFix = "doctor_fix",
    DoctorSpent = "doctor_spent",
    DoctorSpentEach = "doctor_spent_each",
    DoctorUnread = "doctor_unread",
    CredAgentCli = "cred_agent_cli",
    CredUnknown = "cred_unknown",
    CredKeptOnly = "cred_kept_only",
    CredFreeTier = "cred_free_tier",
    CredValue = "cred_value",
    CredStored = "cred_stored",
    CredNotStored = "cred_not_stored",
    CredTooLong = "cred_too_long",
    CredLoggedIn = "cred_logged_in",
    CredNoLogin = "cred_no_login",
    CredUnchecked = "cred_unchecked",
    ActAskCancel = "act_ask_cancel",
    ActAskEnable = "act_ask_enable",
    ActAskDisable = "act_ask_disable",
    ActAskApply = "act_ask_apply",
    ActEnabled = "act_enabled",
    ActDisabled = "act_disabled",
    ActApplied = "act_applied",
    ScriptForm = "script_form",
    ReadAtTerminal = "read_at_terminal",
    ReadFailed = "read_failed",
    GoalRow = "goal_row",
    GoalLeftOut = "goal_left_out",
    GoalUnknown = "goal_unknown",
    LogGone = "log_gone",
    PolicySame = "policy_same",
    PolicyNoPlan = "policy_no_plan",
    PolicyCut = "policy_cut",
    PolicyUnread = "policy_unread",
    ActUnnamed = "act_unnamed",
    OpenUnnamed = "open_unnamed",
    OpenChanged = "open_changed",
}

type Catalog = BTreeMap<String, String>;

static KO: LazyLock<Catalog> = LazyLock::new(|| catalog(include_str!("../messages/ko.toml")));
static EN: LazyLock<Catalog> = LazyLock::new(|| catalog(include_str!("../messages/en.toml")));

fn catalog(source: &str) -> Catalog {
    let table: toml::Table = source.parse().expect("bundled messages are TOML");
    table
        .into_iter()
        .map(|(key, value)| match value {
            toml::Value::String(text) if !text.trim().is_empty() => (key, text),
            _ => panic!("expected a nonempty message for {key}"),
        })
        .collect()
}

/// `msg` in `locale`, its placeholders filled from `args`. A key missing from
/// the locale falls back to English, then to the key itself.
pub(crate) fn say(locale: Locale, msg: Msg, args: &[(&str, &str)]) -> String {
    let selected = match locale {
        Locale::Ko => &*KO,
        _ => &*EN,
    };
    let template = selected
        .get(msg.key())
        .or_else(|| EN.get(msg.key()))
        .map_or(msg.key(), String::as_str);
    // In one pass: a value may hold what reads as another placeholder.
    let (mut text, mut rest) = (String::new(), template);
    while let Some((before, after)) = rest.split_once('{') {
        text.push_str(before);
        let filled = after.split_once('}').and_then(|(name, after)| {
            let (_, value) = args.iter().find(|(known, _)| *known == name)?;
            Some((*value, after))
        });
        let (value, after) = filled.unwrap_or(("{", after));
        text.push_str(value);
        rest = after;
    }
    text + rest
}

/// One line of `msg`, for a reply.
pub(crate) fn line(locale: Locale, msg: Msg, args: &[(&str, &str)]) -> String {
    say(locale, msg, args) + "\n"
}

/// What one light command prints, and its exit code.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Reply {
    pub(crate) code: u8,
    pub(crate) out: String,
    pub(crate) err: String,
}

impl Reply {
    pub(crate) fn out(code: u8, out: String) -> Self {
        Self {
            code,
            out,
            err: String::new(),
        }
    }

    pub(crate) fn err(code: u8, err: String) -> Self {
        Self {
            code,
            out: String::new(),
            err,
        }
    }

    /// This reply, with what an earlier one said before it.
    pub(crate) fn after(mut self, said: String) -> Self {
        self.out.insert_str(0, &said);
        self
    }

    pub(crate) fn emit(self) -> ExitCode {
        // A reader that left (`orch status | head`) does not change the result.
        let _ = std::io::stdout().write_all(self.out.as_bytes());
        let _ = std::io::stderr().write_all(self.err.as_bytes());
        ExitCode::from(self.code)
    }
}

pub(crate) fn status(json: bool) -> Reply {
    status_reply(
        orch_client::state_root().and_then(|root| orch_client::status(&root)),
        json,
    )
}

pub(crate) fn stop() -> Reply {
    stop_reply(orch_client::state_root().and_then(|root| orch_client::stop(&root)))
}

/// DESIGN §22.4: 0 when the manager answered, 3 when the store was read
/// without it, 4 when there is no installation, 1 when nothing was read.
fn status_reply(report: Result<StatusReport, ClientError>, json: bool) -> Reply {
    let l = locale();
    let report = match report {
        Ok(report) => report,
        Err(error) => {
            let why = say(l, why(&error), &[]);
            return Reply::err(1, line(l, Msg::StatusUnread, &[("why", &why)]));
        }
    };
    let code = report.exit_code();
    let Some(status) = report.status.as_ref() else {
        return Reply::err(code, line(l, Msg::StatusNotInstalled, &[]));
    };
    if !json {
        return Reply::out(code, summary(status, code == 0));
    }
    match report.to_json() {
        Ok(Some(doc)) => Reply::out(code, doc + "\n"),
        _ => Reply::err(1, line(status.modes.locale, Msg::StatusNotJson, &[])),
    }
}

fn stop_reply(outcome: Result<StopOutcome, ClientError>) -> Reply {
    let l = locale();
    match outcome {
        Ok(StopOutcome::Answered(reply)) => {
            let said = [Msg::StopAccepted, Msg::StopRefused, Msg::StopUnclear];
            answered(&reply, line(l, Msg::StopDone, &[]), said)
        }
        Ok(StopOutcome::Requested) => Reply::err(3, line(l, Msg::StopRequested, &[])),
        Ok(StopOutcome::Nothing) => Reply::out(0, line(l, Msg::StopNothing, &[])),
        Ok(StopOutcome::AlreadyRequested) => Reply::err(3, line(l, Msg::StopAlreadyRequested, &[])),
        Err(ClientError::Offline(_)) => Reply::err(3, line(l, Msg::StopNoFile, &[])),
        // The caller check refuses a stop from under an agent CLI (§2.1) with
        // the same kind as an unreadable installation.
        Err(ClientError::Protocol(_)) => Reply::err(1, line(l, Msg::StopAgentCli, &[])),
        Err(error) => {
            let why = say(l, why(&error), &[]);
            Reply::err(1, line(l, Msg::StopFailed, &[("why", &why)]))
        }
    }
}

/// The question before an action the person named runs, and what is said once it ran.
fn words(params: &ActionParams) -> (Msg, Msg) {
    use ActionParams as P;
    match params {
        P::Stop { target: None, .. } => (Msg::ActAskStopAll, Msg::StopDone),
        P::Stop { .. } => (Msg::ActAskStop, Msg::ActStopped),
        P::Pause { .. } => (Msg::ActAskPause, Msg::ActPaused),
        P::Resume { target: None, .. } => (Msg::ActAskResumeAll, Msg::ActResumedAll),
        P::Resume { .. } => (Msg::ActAskResume, Msg::ActResumed),
        P::GoalCancel { .. } => (Msg::ActAskCancel, Msg::ActAccepted),
        P::OfferingEnable { .. } => (Msg::ActAskEnable, Msg::ActEnabled),
        P::OfferingDisable { .. } => (Msg::ActAskDisable, Msg::ActDisabled),
        P::ControlApply { .. } => (Msg::ActAskApply, Msg::ActApplied),
        // No sentence and no command names any other action than a release.
        _ => (Msg::ActAskRelease, Msg::ActReleased),
    }
}

/// What the words of an action name, as ids only. `None` when one of them cannot be shown whole:
/// nobody could tell what they agree to.
fn names(params: &ActionParams) -> Option<[(&'static str, &str); 2]> {
    use ActionParams as P;
    let (target, route) = match params {
        P::Stop { target, .. } | P::Resume { target, .. } => (target.as_deref(), None),
        P::HoldRetryRoute {
            card_id,
            offering_id,
        } => (Some(card_id.as_str()), Some(offering_id.as_str())),
        P::GoalCancel { goal_id: id }
        | P::OfferingEnable { offering_id: id }
        | P::OfferingDisable { offering_id: id } => (Some(id.as_str()), None),
        P::Pause { target: None, .. } | P::ControlApply { .. } => (None, None),
        _ => return None,
    };
    let whole = target.into_iter().chain(route).all(is_plain);
    whole.then_some([
        ("target", target.unwrap_or_default()),
        ("route", route.unwrap_or_default()),
    ])
}

/// The answer to an action that [`names`] cannot name.
fn unnamed() -> Reply {
    Reply::err(1, line(locale(), Msg::ActUnnamed, &[]))
}

/// The question that shows `params` to the person before they are sent (§18.1), or what to
/// answer instead of one that cannot say what it is about.
pub(crate) fn question(params: &ActionParams) -> Result<String, Reply> {
    let names = names(params).ok_or_else(unnamed)?;
    Ok(say(locale(), words(params).0, &names))
}

/// `text`, on one line.
pub(crate) fn short(text: &DisplayText) -> String {
    let more = if text.truncated { "\u{2026}" } else { "" };
    text.text.replace('\n', " ") + more
}

/// As [`question`] for a resume that lifts what `row` tells of: what changed in a repository is
/// shown with it (§7.1). The row names every kind of change, and the files only as far as its
/// detail goes (§27.4).
pub(crate) fn resume_question(params: &ActionParams, row: &TodoItem) -> Result<String, Reply> {
    let asked = question(params)?;
    let Some(kinds) = &row.repo_changes else {
        return Ok(asked);
    };
    let kinds: Vec<_> = kinds.iter().map(worded).collect();
    let detail = match (kinds.join(", "), row.detail.as_ref().map(short)) {
        // The repository is as it was before.
        (kinds, None) if kinds.is_empty() => return Ok(asked),
        (kinds, None) => kinds,
        (kinds, Some(files)) if kinds.is_empty() => files,
        (kinds, Some(files)) => format!("{kinds} ({files})"),
    };
    let changed = say(locale(), Msg::ActPausedFor, &[("detail", &detail)]);
    Ok(format!("{changed}\n{asked}"))
}

/// As [`question`] for a full stop: it says how many attempts end (§18.1).
pub(crate) fn stop_question(root: &Path) -> String {
    let status = orch_client::status(root).ok().and_then(|r| r.status);
    let running = status.map_or_else(|| "?".to_owned(), |s| s.counters.running.to_string());
    let running = [("running", running.as_str())];
    say(locale(), Msg::ActAskStopAll, &running)
}

/// Run one action the person named (§11.2, §18.1). Where the engine asks for a person's own word
/// (§27.5), `agree` gets it for the question it is given, or says what to answer instead.
///
/// A resume of everything that names no row also asks about a repository that changed outside orch:
/// that stop is lifted only by an answer to what changed.
pub(crate) fn act(
    params: ActionParams,
    row: Option<&TodoItem>,
    agree: impl Fn(&str) -> Result<(), Reply>,
) -> Reply {
    let everything = row.is_none() && matches!(params, ActionParams::Resume { target: None, .. });
    let first = once(params, row, &agree);
    if !everything || first.as_ref().is_ok_and(|reply| reply.code != 0) {
        return first.unwrap_or_else(|nothing| nothing);
    }
    let standing = orch_client::state_root().and_then(|root| orch_client::standing(&root));
    let mut rows = standing.unwrap_or_default().into_iter();
    let Some((params, row)) = rows.find(|(_, row)| row.repo_changes.is_some()) else {
        return first.unwrap_or_else(|nothing| nothing);
    };
    let said = first.map_or_else(|_| String::new(), |reply| reply.out);
    let second = match resume_question(&params, &row).and_then(|asked| agree(&asked)) {
        Ok(()) => once(params, Some(&row), &|_: &str| Ok(())).unwrap_or_else(|gone| gone),
        Err(reply) => reply,
    };
    second.after(said)
}

/// One action, sent only when it can be named. `Err` is the answer to a resume that found nothing
/// to lift.
fn once(
    params: ActionParams,
    row: Option<&TodoItem>,
    agree: &impl Fn(&str) -> Result<(), Reply>,
) -> Result<Reply, Reply> {
    let l = locale();
    let Some(names) = names(&params) else {
        return Ok(unnamed());
    };
    let (op, (ask, done)) = (params.action(), words(&params));
    let (asked, done) = (say(l, ask, &names), line(l, done, &names));
    let not_stopped = match &params {
        ActionParams::Resume { target: None, .. } => Some(line(l, Msg::ActNothingStopped, &[])),
        ActionParams::Resume { .. } => Some(line(l, Msg::ActNotStopped, &names)),
        _ => None,
    };
    let send = |params, row| {
        orch_client::state_root().and_then(|root| orch_client::act(&root, params, row))
    };
    let mut sent = send(params, row);
    if let Ok(reply) = &sent
        && reply.status == ActionStatus::NeedsConfirm
        && let Some(challenge) = &reply.challenge
    {
        // The yes is to the action that was sent. An answer that asks about another one or says
        // more than its question is not taken for it (§27.5).
        if challenge.op != op
            || challenge.challenge_id.trim().is_empty()
            || reply.error.is_some()
            || reply.result.is_some()
        {
            return Ok(Reply::err(1, line(l, Msg::ActUnclear, &[])));
        }
        if let Err(reply) = agree(&asked) {
            return Ok(reply);
        }
        let challenge_id = challenge.challenge_id.clone();
        sent = send(ActionParams::Confirm { challenge_id }, None);
    }
    if let (Ok(reply), Some(said)) = (&sent, not_stopped)
        && reply.status == ActionStatus::Rejected
        && reply.error.as_ref().is_some_and(|e| e.code == "not_found")
    {
        return Err(Reply::err(1, said));
    }
    Ok(match sent {
        Ok(reply) => answered(
            &reply,
            done,
            [Msg::ActAccepted, Msg::ActRefused, Msg::ActUnclear],
        ),
        // As for a stop: under an agent CLI the caller check refuses with this kind.
        Err(ClientError::Protocol(_)) => Reply::err(1, line(l, Msg::ActAgentCli, &[])),
        // It was not sent, so nothing is left to check.
        Err(ClientError::Incompatible) => Reply::err(1, line(l, Msg::WhyVersion, &[])),
        Err(error) => {
            let why = say(l, why(&error), &[]);
            Reply::err(exit_code(&error), line(l, Msg::ActFailed, &[("why", &why)]))
        }
    })
}

pub(crate) fn unknown_vendor(name: &str) -> Reply {
    let name = typed(name);
    let args = [("name", name.as_str())];
    Reply::err(2, line(locale(), Msg::ActUnknownVendor, &args))
}

/// §27.5: an action that was done or accepted carries no error, no challenge
/// (needs_confirm only) and no result (none of these has one). An answer that does is
/// not taken as either: exit 1, nothing on stdout, and nothing sent again.
fn answered(reply: &ActionResponse, done: String, said: [Msg; 3]) -> Reply {
    let l = locale();
    let [accepted, refused, unclear] = said;
    let clean = reply.error.is_none() && reply.challenge.is_none() && reply.result.is_none();
    match reply.status {
        ActionStatus::Done if clean => Reply::out(0, done),
        ActionStatus::Accepted if clean => Reply::out(0, line(l, accepted, &[])),
        ActionStatus::Done | ActionStatus::Accepted => Reply::err(1, line(l, unclear, &[])),
        _ => {
            let code = reply.error.as_ref().map_or("unknown", |e| plain(&e.code));
            Reply::err(1, line(l, refused, &[("code", code)]))
        }
    }
}

/// 3 when no manager answers, else 1.
pub(crate) fn exit_code(error: &ClientError) -> u8 {
    let gone = matches!(error, ClientError::Offline(_)) && !error.is_busy();
    if gone { 3 } else { 1 }
}

pub(crate) fn why(error: &ClientError) -> Msg {
    match error {
        e if e.is_busy() => Msg::WhyBusy,
        ClientError::Offline(_) => Msg::WhyOffline,
        ClientError::AccessDenied => Msg::WhyDenied,
        ClientError::Incompatible => Msg::WhyVersion,
        _ => Msg::WhyOther,
    }
}

/// Whether a terminal shows every character of `s`, and on one line.
pub(crate) fn shows(s: &str) -> bool {
    !s.contains('\n') && is_terminal_safe(s)
}

/// `s` with `?` for each character that a terminal would act on or hide.
pub(crate) fn legible(s: &str) -> String {
    let shown = |c: char| shows(c.encode_utf8(&mut [0; 4]));
    s.chars().map(|c| if shown(c) { c } else { '?' }).collect()
}

/// A mistyped `word`, shown again: the first of a long one, marked as cut.
pub(crate) fn typed(word: &str) -> String {
    let start: String = word.chars().take(40).collect();
    let more = if start == word { "" } else { "\u{2026}" };
    legible(&start) + more
}

/// Whether `s` is plainly an id or a wire name. It has no greatest length: a cut one is no name.
fn is_plain(s: &str) -> bool {
    let known = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':');
    !s.is_empty() && s.bytes().all(known)
}

/// An id or wire name as received, or `?` when it is not plainly one. This is for lines that only
/// tell something: what an action is about goes through [`names`].
pub(crate) fn plain(s: &str) -> &str {
    if is_plain(s) { s } else { "?" }
}

/// The words for `name`, a wire name of the contract, among the messages of `group`.
fn word(group: &str, name: &str) -> Option<Msg> {
    let own = |msg: &&Msg| {
        let key = msg.key().strip_prefix(group);
        key.and_then(|key| key.strip_prefix('_')) == Some(name)
    };
    Msg::ALL.iter().find(own).copied()
}

/// A wire name in the words a person reads.
fn worded_name(l: Locale, group: &str, name: &str) -> String {
    word(group, name).map_or_else(|| plain(name).to_owned(), |msg| say(l, msg, &[]))
}

/// The stop that `item` is about, read without a manager: its row has the number of the stop,
/// which nothing else tells. The rows come in the order of the stops.
fn stop_of<'a>(s: &'a StatusJson, item: &TodoBrief) -> Option<&'a StopState> {
    let mut rows =
        (s.todo.iter()).filter(|t| t.kind == TodoKind::ResumeScope && t.target.is_none());
    let at = rows.position(|t| t.item_id == item.item_id)?;
    let stops = s.engine.stops.iter();
    stops
        .filter(|stop| !matches!(stop.scope.as_str(), "all" | "repo"))
        .nth(at)
}

/// What waits in `item` and what to do about it, after the id or the CLI it is about.
fn what_to_do(s: &StatusJson, item: &TodoBrief, online: bool) -> String {
    let l = s.modes.locale;
    let target = item.target.as_ref().map(|t| t.id.as_str());
    // Without a target, the id ends with the CLI, the route or what was stopped.
    let rest = item.item_id.split_once(':').map(|(_, rest)| rest);
    let numbered = (!online).then(|| stop_of(s, item)).flatten();
    let rest = numbered.map_or(rest, |stop| stop.targets.first().map(String::as_str));
    let named = match item.kind {
        TodoKind::CredentialMissing
        | TodoKind::AgyLogin
        | TodoKind::CliStopped
        | TodoKind::OfferingOff
        | TodoKind::PaidCredits
        | TodoKind::ResumeScope => rest.filter(|rest| *rest != "all"),
        _ => None,
    };
    // The to-do list has one kind for every partial stop; the stop itself says which it is.
    let stop = target.or(rest).and_then(|id| {
        let of = |s: &&StopState| s.targets.iter().any(|t| t == id);
        Some((s.engine.stops.iter().find(of)?.scope.as_str(), id))
    });
    let command = stop.map_or("orch".to_owned(), |(scope, id)| {
        format!("orch resume --{} {}", plain(scope), plain(id))
    });
    let phase = target.and_then(|id| s.goals.iter().find(|g| g.goal_id == id));
    let what = match (item.kind, phase.map(|g| g.phase)) {
        (TodoKind::CredentialMissing, _) if named.is_some() => Some(Msg::TodoCliLogin),
        (TodoKind::AgyLogin, _) => Some(Msg::TodoCliLogin),
        (TodoKind::ResumeScope, _) if stop.is_some_and(|(scope, _)| scope == "repo") => {
            Some(Msg::TodoRepoChanged)
        }
        // `orch resume` of anything but a full stop is for a manager that runs.
        (TodoKind::ResumeScope, _) if !online => Some(Msg::TodoOfflineScope),
        (TodoKind::ResumePause, _) if !online => Some(Msg::TodoOfflinePause),
        (TodoKind::Phase0Waiting, Some(GoalPhase::Questioning)) => Some(Msg::TodoPhase0Questions),
        // Here nothing but an account is waited for. Elsewhere it may be the person.
        (
            TodoKind::Phase0Waiting,
            Some(GoalPhase::Intake | GoalPhase::Planning | GoalPhase::Running),
        ) => Some(Msg::TodoPhase0NoRoute),
        (kind, _) => word("todo", kind.as_str()),
    };
    let what = what.map_or_else(
        || plain(item.kind.as_str()).to_owned(),
        |w| say(l, w, &[("command", &command)]),
    );
    match target.or(named) {
        Some(name) => say(
            l,
            Msg::SummaryAbout,
            &[("name", plain(name)), ("what", &what)],
        ),
        None => what,
    }
}

/// The human `orch status`: counts, stops and the queue pause, goals and to-do
/// items, one per line, in words. The contract's wire names are for `--json`. A pause shows
/// without its reason (render.py `_pause_text`).
fn summary(s: &StatusJson, online: bool) -> String {
    let l = s.modes.locale;
    let c = &s.counters;
    let answer = say(
        l,
        if online {
            Msg::SummaryOnline
        } else {
            Msg::SummaryOffline
        },
        &[],
    );
    let n = |v: i64| v.to_string();
    let mut out = vec![
        say(
            l,
            Msg::SummaryManager,
            &[
                ("answer", &answer),
                ("state", &worded_name(l, "state", s.engine.state.as_str())),
            ],
        ),
        say(
            l,
            Msg::SummaryCounters,
            &[
                ("merged", &n(c.merged_today)),
                ("running", &n(c.running)),
                ("judging", &n(c.judging)),
                ("queue", &n(c.merge_queue)),
                ("held", &n(c.held)),
                ("human", &n(c.waiting_human)),
            ],
        ),
    ];
    let mut stops: Vec<String> = s
        .engine
        .stops
        .iter()
        .map(|stop| {
            let targets: Vec<&str> = stop.targets.iter().map(|t| plain(t)).collect();
            let targets = targets.join(" ");
            match word("scope", &stop.scope) {
                Some(scope) => say(l, scope, &[("target", &targets)]),
                None => format!("{} {targets}", plain(&stop.scope)),
            }
        })
        .collect();
    // The engine gives no reason for a pause that the contract has no word for.
    if s.engine.paused_reason.is_some() || s.engine.state == EngineState::Paused {
        stops.push(say(l, Msg::SummaryPaused, &[]));
    }
    let stops = if stops.is_empty() {
        say(l, Msg::SummaryNoStops, &[])
    } else {
        stops.join(", ")
    };
    out.push(say(l, Msg::SummaryStops, &[("stops", &stops)]));
    out.push(say(
        l,
        Msg::SummaryGoals,
        &[("count", &s.goals.len().to_string())],
    ));
    for g in &s.goals {
        out.push(say(
            l,
            Msg::SummaryGoal,
            &[
                ("goal", plain(&g.goal_id)),
                ("phase", &worded_name(l, "phase", g.phase.as_str())),
                ("merged", &n(g.cards_merged)),
                ("total", &n(g.cards_total)),
                ("held", &n(g.held)),
            ],
        ));
    }
    out.push(say(
        l,
        Msg::SummaryTodo,
        &[("count", &s.todo.len().to_string())],
    ));
    for t in &s.todo {
        out.push(say(
            l,
            Msg::SummaryItem,
            &[
                ("urgency", &worded_name(l, "urgency", t.urgency.as_str())),
                ("what", &what_to_do(s, t, online)),
            ],
        ));
    }
    out.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_contract::{CONTRACT_VERSION, Urgency};
    use serde_json::json;

    fn ko(msg: Msg) -> String {
        say(Locale::Ko, msg, &[])
    }

    /// As it is said before a status is read: in the language of whoever runs the tests.
    fn here(msg: Msg) -> String {
        say(locale(), msg, &[])
    }

    fn sample() -> StatusJson {
        serde_json::from_value(json!({
            "contract_version": CONTRACT_VERSION, "at": 2.0,
            "engine": {"state": "running", "run_id": "r", "started_at": 1.0,
                "heartbeat_age_s": 0.0, "lease": "held",
                "stops": [{"scope": "all", "targets": [], "since": 1.0},
                          {"scope": "card", "targets": ["C00001", "\u{1b}[2J"], "since": 1.0}],
                "paused_reason": null},
            "modes": {"run_mode": "foreground", "judge_diversity": "cross_vendor",
                "approval_default": "review_important", "locale": "ko",
                "onboarding_tier": 1, "human_reserve_pct": 20},
            "counters": {"merged_today": 1, "running": 2, "judging": 3, "merge_queue": 4,
                "held": 5, "waiting_human": 6},
            "limits": [],
            "goals": [{"goal_id": "G1", "phase": "running", "playbook": "feature",
                "cards_total": 5, "cards_merged": 1, "held": 3}],
            "todo": [{"item_id": "T1", "kind": "unhold", "urgency": "decide_now",
                "target": {"kind": "C", "id": "C00001"}}]
        }))
        .unwrap()
    }

    fn reply(fields: serde_json::Value) -> Box<ActionResponse> {
        let mut doc = json!({"request_id": "0".repeat(32)});
        doc.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        Box::new(serde_json::from_value(doc).unwrap())
    }

    /// Going on with a changed repository accepts it, so what changed is in the question.
    #[test]
    fn the_question_of_a_resume_shows_what_changed() {
        let mut row = json!({"item_id": "resume_scope:R1", "version": 3, "kind": "resume_scope",
            "urgency": "decide_now", "level": "high", "target": {"kind": "R", "id": "R1"},
            "title": {"key": "todo.resume_scope.repo_changed.title", "args": {"repo_id": "R1"},
                "text_args": {}},
            "detail": {"text": "main: moved\u{1b}[2J", "origin": "worker", "tainted": true,
                "truncated": false},
            "repo_changes": [], "created_at": 1.0, "actions": []});
        let params = ActionParams::Resume {
            scope: "repo".into(),
            target: Some("R1".into()),
        };
        let asked = |row: &serde_json::Value| {
            resume_question(&params, &serde_json::from_value(row.clone()).unwrap()).unwrap()
        };
        let changed = asked(&row);
        assert!(changed.contains("main: moved") && !changed.contains('\u{1b}'));
        assert!(changed.ends_with(&question(&params).unwrap()));
        assert!(!changed.contains('\u{2026}'));
        // The person is told that there is more than they see.
        row["detail"]["truncated"] = json!(true);
        assert!(asked(&row).contains("main: moved\u{2026}"));
        row["detail"] = json!(null);
        assert_eq!(asked(&row), question(&params).unwrap());
    }

    /// Hangul syllables and jamo, the letters R5 keeps out of source.
    fn hangul(c: char) -> bool {
        matches!(c, '\u{1100}'..='\u{11ff}' | '\u{3130}'..='\u{318f}' | '\u{ac00}'..='\u{d7a3}')
    }

    #[test]
    fn this_file_holds_no_sentence_and_both_catalogs_hold_every_message() {
        let source = include_str!("light.rs");
        assert!(!source.chars().any(hangul), "a Hangul literal in light.rs");
        let keys: Vec<&str> = Msg::ALL.iter().map(|m| m.key()).collect();
        for catalog in [&*KO, &*EN] {
            assert_eq!(catalog.keys().map(String::as_str).collect::<Vec<_>>(), {
                let mut sorted = keys.clone();
                sorted.sort_unstable();
                sorted
            });
        }
        let holes = |t: &str| -> Vec<String> {
            t.split('{')
                .skip(1)
                .map(|rest| rest.split('}').next().unwrap().to_owned())
                .collect()
        };
        for key in keys {
            assert_eq!(holes(&KO[key]), holes(&EN[key]), "{key}");
            assert!(EN[key].is_ascii(), "{key}");
            // A layout without words, such as an item line, reads the same in both.
            assert!(KO[key].chars().any(hangul) || KO[key] == EN[key], "{key}");
        }
    }

    #[test]
    fn a_message_fills_its_holes_and_falls_back_to_english() {
        assert_eq!(
            say(Locale::En, Msg::StopRefused, &[("code", "forbidden")]),
            "The manager did not accept the stop (forbidden)."
        );
        assert!(ko(Msg::StopRefused).contains("{code}"));
        assert!(!say(Locale::Ko, Msg::StopRefused, &[("code", "x")]).contains("{code}"));
    }

    /// A folder can be called as a placeholder is.
    #[test]
    fn a_value_is_not_read_as_part_of_the_message() {
        let args = [("folder", "/work/{state}"), ("state", "/orch")];
        let asked = say(Locale::En, Msg::OpenAdd, &args);
        assert!(asked.contains("registered: /work/{state}\n"), "{asked}");
        assert!(asked.contains("records in /orch."), "{asked}");
    }

    /// `orch resume` sends the person here for the name of what is stopped.
    #[test]
    fn the_summary_names_a_long_route_whole() {
        let route = format!("claude.claude_plan.{}.high", "a".repeat(64));
        let mut status = sample();
        status.engine.stops[1].targets = vec![route.clone()];
        assert!(summary(&status, true).contains(&format!(" {route}\n")));
    }

    #[test]
    fn the_summary_names_counts_stops_goals_and_items_but_never_raw_text() {
        let text = summary(&sample(), true);
        let expected = [
            say(
                Locale::Ko,
                Msg::SummaryManager,
                &[
                    ("answer", &ko(Msg::SummaryOnline)),
                    ("state", &ko(Msg::StateRunning)),
                ],
            ),
            say(
                Locale::Ko,
                Msg::SummaryCounters,
                &[
                    ("merged", "1"),
                    ("running", "2"),
                    ("judging", "3"),
                    ("queue", "4"),
                    ("held", "5"),
                    ("human", "6"),
                ],
            ),
            say(
                Locale::Ko,
                Msg::SummaryStops,
                &[(
                    "stops",
                    &format!(
                        "{}, {}",
                        ko(Msg::ScopeAll),
                        say(Locale::Ko, Msg::ScopeCard, &[("target", "C00001 ?")])
                    ),
                )],
            ),
            say(Locale::Ko, Msg::SummaryGoals, &[("count", "1")]),
            say(
                Locale::Ko,
                Msg::SummaryGoal,
                &[
                    ("goal", "G1"),
                    ("phase", &ko(Msg::PhaseRunning)),
                    ("merged", "1"),
                    ("total", "5"),
                    ("held", "3"),
                ],
            ),
            say(Locale::Ko, Msg::SummaryTodo, &[("count", "1")]),
            say(
                Locale::Ko,
                Msg::SummaryItem,
                &[
                    ("urgency", &ko(Msg::UrgencyDecideNow)),
                    (
                        "what",
                        &say(
                            Locale::Ko,
                            Msg::SummaryAbout,
                            &[("name", "C00001"), ("what", &ko(Msg::TodoUnhold))],
                        ),
                    ),
                ],
            ),
        ];
        assert_eq!(text, expected.join("\n") + "\n");
        assert!(!text.contains('\u{1b}'));
        assert!(summary(&sample(), false).contains(&ko(Msg::SummaryOffline)));
        let mut english = sample();
        english.modes.locale = Locale::En;
        assert!(summary(&english, true).is_ascii());
        let mut empty = sample();
        empty.engine.stops.clear();
        empty.goals.clear();
        empty.todo.clear();
        let none = say(
            Locale::Ko,
            Msg::SummaryStops,
            &[("stops", &ko(Msg::SummaryNoStops))],
        );
        assert!(summary(&empty, true).contains(&format!("\n{none}\n")));
    }

    /// `orch status --json` gives a program the codes. A person gets words for every one of them,
    /// and what to do.
    #[test]
    fn the_summary_says_everything_in_words() {
        for phase in GoalPhase::ALL {
            assert!(word("phase", phase.as_str()).is_some(), "{phase:?}");
        }
        for state in EngineState::ALL {
            assert!(word("state", state.as_str()).is_some(), "{state:?}");
        }
        for urgency in Urgency::ALL {
            assert!(word("urgency", urgency.as_str()).is_some(), "{urgency:?}");
        }

        let mut status = sample();
        status.engine.stops.clear();
        status.goals[0].phase = GoalPhase::Intake;
        let item = |id: &str, kind: &str, goal: Option<&str>| {
            let target = goal.map(|id| json!({"kind": "G", "id": id}));
            serde_json::from_value(json!({
                "item_id": id, "kind": kind, "urgency": "decide_now", "target": target,
            }))
            .unwrap()
        };
        for kind in TodoKind::ALL {
            status.todo = vec![item("x:all", kind.as_str(), None)];
            let text = summary(&status, true);
            let code = plain(kind.as_str());
            assert!(!text.contains(code) && !text.contains(":all"), "{text}");
        }
        // What is stopped, as the engine names it, and how it goes on.
        for (scope, target, resume) in [
            ("all", None, None),
            ("card", Some("C00012"), Some("orch resume --card C00012")),
            ("offering", Some("r.a"), Some("orch resume --offering r.a")),
            (
                "vendor",
                Some("google"),
                Some("orch resume --vendor google"),
            ),
            ("repo", Some("R1"), None),
        ] {
            let targets: Vec<_> = target.into_iter().collect();
            let stop = json!({"scope": scope, "targets": targets, "since": 1.0});
            status.engine.stops = vec![serde_json::from_value(stop).unwrap()];
            let id = format!("resume_scope:{}", target.unwrap_or("all"));
            status.todo = vec![item(&id, "resume_scope", None)];
            for locale in [Locale::Ko, Locale::En] {
                status.modes.locale = locale;
                let text = summary(&status, true);
                let words = word("scope", scope).unwrap_or_else(|| panic!("no words: {scope}"));
                let words = say(locale, words, &[("target", target.unwrap_or(""))]);
                let stops = say(locale, Msg::SummaryStops, &[("stops", &words)]);
                assert!(text.contains(&format!("\n{stops}\n")), "{text}");
                assert!(text.contains(resume.unwrap_or("")), "{text}");
                // Only a look at what changed says whether a repository may go on.
                let changed = text.contains(&say(locale, Msg::TodoRepoChanged, &[]));
                assert_eq!(changed, scope == "repo", "{text}");
            }
        }
        // Without a manager the rows name the number of a stop, and `orch resume` has nobody to
        // send to. A full stop is lifted by a start all the same.
        let stops = [
            ("all", None),
            ("card", Some("C00001")),
            ("vendor", Some("google")),
            ("offering", Some("r.a")),
            ("repo", Some("R1")),
        ];
        let stops = stops.map(|(scope, target)| {
            let targets: Vec<_> = target.into_iter().collect();
            json!({"scope": scope, "targets": targets, "since": 1.0})
        });
        status.engine.stops = serde_json::from_value(json!(stops)).unwrap();
        let repo = json!({"kind": "R", "id": "R1"});
        let mut changed: TodoBrief = item("resume_scope:R1", "resume_scope", None);
        changed.target = Some(serde_json::from_value(repo).unwrap());
        status.todo = vec![
            item("resume_all:1", "resume_all", None),
            item("resume_scope:2", "resume_scope", None),
            item("resume_scope:3", "resume_scope", None),
            item("resume_scope:7", "resume_scope", None),
            changed,
            item("resume_pause:all", "resume_pause", None),
        ];
        for locale in [Locale::Ko, Locale::En] {
            status.modes.locale = locale;
            let text = summary(&status, false);
            for (name, command) in [
                ("C00001", "orch resume --card C00001"),
                ("google", "orch resume --vendor google"),
                ("r.a", "orch resume --offering r.a"),
            ] {
                let what = say(locale, Msg::TodoOfflineScope, &[("command", command)]);
                let about = [("name", name), ("what", what.as_str())];
                assert!(
                    text.contains(&say(locale, Msg::SummaryAbout, &about)),
                    "{text}"
                );
            }
            for told in [
                Msg::TodoResumeAll,
                Msg::TodoRepoChanged,
                Msg::TodoOfflinePause,
            ] {
                assert!(text.contains(&say(locale, told, &[])), "{told:?} {text}");
            }
        }
        status.engine.stops.clear();
        // What the first person who tried it saw, and a login that was lost later.
        status.todo = vec![
            item("credential_missing:all", "credential_missing", None),
            item("phase0_waiting:G1", "phase0_waiting", Some("G1")),
            item("credential_missing:codex", "credential_missing", None),
        ];
        for locale in [Locale::Ko, Locale::En] {
            status.modes.locale = locale;
            let text = summary(&status, true);
            for code in [
                "credential_missing",
                "phase0",
                "decide_now",
                "intake",
                ":all",
            ] {
                assert!(!text.contains(code), "{code} in {text}");
            }
            // A manager without a route sees no new login, so the person hears what to do.
            assert!(text.contains(&say(locale, Msg::TodoCredentialMissing, &[])));
            let about = |name, what| {
                let what = say(locale, what, &[]);
                say(
                    locale,
                    Msg::SummaryAbout,
                    &[("name", name), ("what", &what)],
                )
            };
            assert!(
                text.contains(&about("G1", Msg::TodoPhase0NoRoute)),
                "{text}"
            );
            assert!(text.contains(&about("codex", Msg::TodoCliLogin)), "{text}");
            // Nothing says yet which of its reasons a design waits for.
            for (phase, what) in [
                (GoalPhase::Questioning, Msg::TodoPhase0Questions),
                (GoalPhase::Blueprint, Msg::TodoPhase0Waiting),
                (GoalPhase::Running, Msg::TodoPhase0NoRoute),
            ] {
                let mut later = status.clone();
                later.goals[0].phase = phase;
                let text = summary(&later, true);
                assert!(text.contains(&about("G1", what)), "{phase:?} {text}");
            }
        }
    }

    #[test]
    fn a_queue_pause_shows_without_its_reason() {
        let mut paused = sample();
        paused.engine.stops.clear();
        paused.engine.paused_reason = Some("human \u{1b}[2J secret".into());
        let only = say(
            Locale::Ko,
            Msg::SummaryStops,
            &[("stops", &ko(Msg::SummaryPaused))],
        );
        let text = summary(&paused, false);
        assert!(text.contains(&format!("\n{only}\n")), "{text}");
        assert!(!text.contains("secret") && !text.contains('\u{1b}'));
        paused.engine.paused_reason = None;
        assert!(!summary(&paused, false).contains(&format!("\n{only}\n")));
        paused.engine.state = EngineState::Paused;
        assert!(summary(&paused, false).contains(&format!("\n{only}\n")));
        let mut both = sample();
        both.engine.stops.truncate(1);
        both.engine.paused_reason = Some("human".into());
        let stops = format!("{}, {}", ko(Msg::ScopeAll), ko(Msg::SummaryPaused));
        let line = say(Locale::Ko, Msg::SummaryStops, &[("stops", &stops)]);
        assert!(summary(&both, true).contains(&format!("\n{line}\n")));
    }

    #[test]
    fn plain_keeps_ids_and_wire_names_only() {
        for ok in ["G1", "C00001", "decide_now", "a.b:c-d", &"x".repeat(200)] {
            assert_eq!(plain(ok), ok);
        }
        for bad in ["", "two words", "\u{1b}[2J", "\u{c904}"] {
            assert_eq!(plain(bad), "?");
        }
    }

    #[test]
    fn an_unread_status_is_exit_one_with_a_fixed_reason() {
        let busy = status_reply(Err(ClientError::Offline("engine busy".into())), true);
        assert_eq!(busy.code, 1);
        assert!(busy.out.is_empty());
        assert!(busy.err.contains(&here(Msg::WhyBusy)));
        for error in [
            ClientError::Protocol("secret /path".into()),
            ClientError::ServerInternal,
            ClientError::AccessDenied,
            ClientError::Offline("/private/path".into()),
        ] {
            let r = status_reply(Err(error), false);
            assert_eq!(r.code, 1);
            assert!(!r.err.contains("path"));
        }
    }

    #[test]
    fn a_clean_stop_answer_is_exit_zero() {
        let done = stop_reply(Ok(StopOutcome::Answered(reply(json!({"status": "done"})))));
        assert_eq!(done, Reply::out(0, here(Msg::StopDone) + "\n"));
        let accepted = stop_reply(Ok(StopOutcome::Answered(reply(
            json!({"status": "accepted"}),
        ))));
        assert_eq!(accepted, Reply::out(0, here(Msg::StopAccepted) + "\n"));
    }

    #[test]
    fn a_done_or_accepted_stop_with_more_in_it_is_not_taken_for_one() {
        let error = json!({"code": "forbidden", "message": {"key": "error.denied"}});
        let challenge = json!({"challenge_id": "c1", "op": "stop",
            "op_label": {"key": "todo.resume_all.title"}, "human_only": true, "expires_at": 9.0});
        let result = json!({"kind": "goal", "goal_id": "G1"});
        for status in ["done", "accepted"] {
            for (field, value) in [
                ("error", &error),
                ("challenge", &challenge),
                ("result", &result),
            ] {
                let answer = reply(json!({"status": status, field: value}));
                let r = stop_reply(Ok(StopOutcome::Answered(answer)));
                assert_eq!(
                    r,
                    Reply::err(1, here(Msg::StopUnclear) + "\n"),
                    "{status} {field}"
                );
            }
        }
    }

    #[test]
    fn a_refused_stop_names_its_code_only_when_plain() {
        for status in ["rejected", "stale"] {
            let answer = reply(json!({"status": status,
                "error": {"code": "forbidden", "message": {"key": "error.denied"}}}));
            let r = stop_reply(Ok(StopOutcome::Answered(answer)));
            let refused = line(locale(), Msg::StopRefused, &[("code", "forbidden")]);
            assert_eq!(r, Reply::err(1, refused));
        }
        let odd = reply(json!({"status": "rejected",
            "error": {"code": "\u{1b}]0;title\u{7}", "message": {"key": "error.denied"}}}));
        let r = stop_reply(Ok(StopOutcome::Answered(odd)));
        assert_eq!(r.err, line(locale(), Msg::StopRefused, &[("code", "?")]));
        let r = stop_reply(Ok(StopOutcome::Answered(reply(json!({"status": "stale"})))));
        assert_eq!(
            r.err,
            line(locale(), Msg::StopRefused, &[("code", "unknown")])
        );
    }

    #[test]
    fn a_stop_without_an_answer_says_whether_a_request_file_was_left() {
        let cases = [
            (Ok(StopOutcome::Requested), 3, Msg::StopRequested),
            (
                Ok(StopOutcome::AlreadyRequested),
                3,
                Msg::StopAlreadyRequested,
            ),
            (
                Err(ClientError::Offline("cannot persist".into())),
                3,
                Msg::StopNoFile,
            ),
            (
                Err(ClientError::Protocol(
                    "stop unavailable under an agent CLI".into(),
                )),
                1,
                Msg::StopAgentCli,
            ),
        ];
        for (outcome, code, msg) in cases {
            assert_eq!(stop_reply(outcome), Reply::err(code, here(msg) + "\n"));
        }
        let denied = stop_reply(Err(ClientError::AccessDenied));
        let why = here(Msg::WhyDenied);
        assert_eq!(
            denied,
            Reply::err(1, line(locale(), Msg::StopFailed, &[("why", &why)]))
        );
    }
}
