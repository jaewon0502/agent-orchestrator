//! Bundled messages (§26.5). Substitution preserves the provenance of every text argument.
use orch_contract::{
    DisplayText, Locale, MessageKey, MessageRef, PlainMessageRef, Scalar, TextOrigin,
};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::LazyLock;

type Catalog = BTreeMap<String, String>;

static KO: LazyLock<Catalog> = LazyLock::new(|| catalog(include_str!("../locales/ko.toml")));
static EN: LazyLock<Catalog> = LazyLock::new(|| catalog(include_str!("../locales/en.toml")));

fn catalog(source: &str) -> Catalog {
    // TOML parses unquoted dotted keys into nested tables.
    fn collect(table: toml::Table, prefix: &str, messages: &mut Catalog) {
        for (name, value) in table {
            assert!(
                !name.is_empty() && !name.contains('.'),
                "invalid key: {prefix}{name}"
            );
            let key = format!("{prefix}{name}");
            match value {
                toml::Value::Table(children) => collect(children, &format!("{key}."), messages),
                toml::Value::String(text) if !text.trim().is_empty() => {
                    messages.insert(key, text);
                }
                _ => panic!("expected a nonempty message for {key}"),
            }
        }
    }
    let mut messages = Catalog::new();
    collect(
        source.parse().expect("invalid bundled TOML"),
        "",
        &mut messages,
    );
    messages
}

fn lookup<'a>(selected: &'a Catalog, english: &'a Catalog, key: &'a str) -> &'a str {
    selected
        .get(key)
        .or_else(|| english.get(key))
        .map_or(key, String::as_str)
}

fn localized(locale: Locale, key: &'static str) -> &'static str {
    let selected = match locale {
        Locale::Ko => &KO,
        _ => &EN,
    };
    lookup(selected, &EN, key)
}

fn template(locale: Locale, key: MessageKey) -> &'static str {
    localized(locale, key.as_str())
}

/// No engine-provided reason is displayed when a peer is denied access.
pub fn access_denied(locale: Locale) -> &'static str {
    template(locale, MessageKey::ErrorDenied)
}

const SOURCES: [&str; 6] = [
    "ui.source.engine",
    "ui.source.human",
    "ui.source.model",
    "ui.source.worker",
    "ui.source.external",
    "ui.source.unknown",
];

pub(crate) fn source_label(locale: Locale, origin: TextOrigin) -> &'static str {
    let key = match origin {
        TextOrigin::Engine => SOURCES[0],
        TextOrigin::Human => SOURCES[1],
        TextOrigin::Model => SOURCES[2],
        TextOrigin::Worker => SOURCES[3],
        TextOrigin::External => SOURCES[4],
        _ => SOURCES[5],
    };
    localized(locale, key)
}

const NO_REPORT: &str = "ui.doctor.no_report";

/// Shown for an absent doctor report (§23.1). A lookup never initiates a scan.
pub fn doctor_no_report(locale: Locale) -> &'static str {
    localized(locale, NO_REPORT)
}

macro_rules! screen_text {
    ($($name:ident = $key:literal,)+) => {
        /// Fixed wording of the operating screen (`maedeup::operate`). Tests compare
        /// these keys, never the translated text.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum ScreenText { $($name),+ }

        impl ScreenText {
            pub const ALL: &[Self] = &[$(Self::$name),+];

            pub const fn key(self) -> &'static str {
                match self { $(Self::$name => concat!("ui.operate.", $key)),+ }
            }
        }
    };
}

screen_text! {
    CanvasHello = "canvas.hello",
    CanvasAsk = "canvas.ask",
    CanvasExample = "canvas.example",
    CanvasStarts = "canvas.starts",
    StartFeature = "canvas.start.feature",
    StartBug = "canvas.start.bug",
    StartTidy = "canvas.start.tidy",
    FillFeature = "canvas.fill.feature",
    FillBug = "canvas.fill.bug",
    FillTidy = "canvas.fill.tidy",
    FillFirst = "canvas.fill_first",
    CanvasWaits = "canvas.waits",
    CanvasNotes = "canvas.notes",
    LoneKey = "canvas.key",
    LoneKeyEnter = "canvas.key_enter",
    KeysCanvas = "keys.canvas",
    LoggedIn = "badge.logged_in",
    LoggedInUnsure = "badge.logged_in_unsure",
    BriefWhat = "brief.what",
    BriefScope = "brief.scope",
    BriefLimits = "brief.limits",
    BriefCards = "brief.cards",
    BriefMore = "brief.more",
    BriefLess = "brief.less",
    BriefCommands = "brief.commands",
    HelpMemory = "help.memory",
    PipeBuild = "pipe.build",
    PipeJudge = "pipe.judge",
    PipeYou = "pipe.you",
    PipeMerged = "pipe.merged",
    KeysFinished = "keys.finished",
    ChangeTest = "finish.diff.kind.test",
    ChangeChore = "finish.diff.kind.chore",
    ChangeBuild = "finish.diff.kind.build",
    ChangePlan = "finish.diff.kind.plan",
    AskNote = "ask.note",
    ThenDone = "run.then_done",
    AskAlerts = "alerts.ask",
    AskAlertsKeys = "alerts.keys",
    AlertsLater = "alerts.later",
    ViewOnly = "run.view_only",
    NoAsk = "run.no_ask",
    YouDecide = "run.you_decide",
    SeeOnly = "run.see_only",
    Why = "run.why",
    CardsNow = "run.cards_now",
    CardWaiting = "run.card.waiting",
    CardReady = "run.card.ready",
    CardRunning = "run.card.running",
    CardChecking = "run.card.checking",
    CardRedCheck = "run.card.red_check",
    CardJudging = "run.card.judging",
    CardQueued = "run.card.queued",
    CardMerging = "run.card.merging",
    CardHeld = "run.card.held",
    CardStopped = "run.card.stopped",
    CardEnv = "run.card.waiting_env",
    SizeRaised = "run.size.raised",
    SizeTrivial = "run.size.trivial",
    SizeSmall = "run.size.small",
    SizeStandard = "run.size.standard",
    SizeLarge = "run.size.large",
    DoReading = "run.verb.reading",
    DoEditing = "run.verb.editing",
    DoTesting = "run.verb.testing",
    DoCommand = "run.verb.running",
    DoThinking = "run.verb.thinking",
    DoLimit = "run.verb.waiting_limit",
    DoRetry = "run.verb.retrying",
    DoCompact = "run.verb.compacting",
    DoIdle = "run.verb.idle",
    DoProof = "run.verb.proving",
    HeldCard = "run.hold.card_problem",
    HeldStrikes = "run.hold.strikes",
    HeldBlocked = "run.hold.blocked",
    HeldInfra = "run.hold.infra",
    HeldOverlap = "run.hold.overlap",
    HeldUndo = "run.hold.human_undo",
    HeldOneWay = "run.hold.one_way",
    EngineStarting = "run.engine.starting",
    EnginePaused = "run.engine.paused",
    EngineStopped = "run.engine.stopped",
    EngineDegraded = "run.engine.degraded",
    WhyLease = "run.engine.lease_lost",
    WhyHuman = "run.engine.human",
    StopScope = "run.engine.stops",
    EndSucceeded = "run.outcome.succeeded",
    EndTaskFail = "run.outcome.task_fail",
    EndVerifierFail = "run.outcome.verifier_fail",
    EndVerifierError = "run.outcome.verifier_error",
    EndQuotaExhausted = "run.outcome.quota_exhausted",
    EndBillingBlocked = "run.outcome.billing_blocked",
    EndAuthInvalid = "run.outcome.auth_invalid",
    EndModelUnavailable = "run.outcome.model_unavailable",
    EndHarnessDrift = "run.outcome.harness_drift",
    EndTransient = "run.outcome.transient",
    EndTimeoutInfra = "run.outcome.timeout_infra",
    EndSuperseded = "run.outcome.superseded",
    EndCommanderCheckFail = "run.outcome.commander_check_fail",
    EndResourcePressure = "run.outcome.resource_pressure",
    EndResourceLeak = "run.outcome.resource_leak",
    EndPolicyBlock = "run.outcome.policy_block",
    EndNegativeResult = "run.outcome.negative_result",
    Fyi = "run.fyi",
    AskFeedback = "ask.feedback",
    Preview = "run.preview",
    ProofFrom = "run.proof_from",
    ProofUnread = "run.proof_failed",
    RunIt = "run.run_it",
    KeysProof = "keys.proof",
    Operate = "operate",
    ReadOnly = "read_only",
    StopOnly = "stop_only",
    Offline = "offline",
    Connecting = "connecting",
    StoppedAway = "stopped_away",
    LeaseGone = "lease_gone",
    Stopped = "stopped",
    Paused = "paused",
    TooSmall = "too_small",
    Widen = "widen",
    Goal = "goal",
    Questions = "questions",
    Blueprint = "blueprint",
    Prepare = "prepare",
    Plan = "plan",
    Running = "running.title",
    Loading = "loading",
    LoadFailed = "load_failed",
    Old = "old",
    OldAgain = "old_again",
    OldEnter = "old_enter",
    ApprovalMode = "start.mode",
    StartAuto = "start.auto",
    Attached = "start.attached",
    NotAttached = "start.not_attached",
    FileMasked = "start.masked",
    FileOverLimit = "start.over_limit",
    FileUnreadable = "start.unreadable",
    FilesChanged = "start.files_changed",
    KeysGoal = "keys.goal",
    NewGoal = "new.title",
    AskGoal = "new.ask",
    NewKey = "keys.new",
    FolderEmpty = "folder.empty",
    FolderGit = "folder.git",
    FolderPlain = "folder.plain",
    FolderRefused = "folder.refused",
    FolderDirty = "folder.dirty",
    FolderUncounted = "folder.uncounted",
    PickFolder = "folder.pick",
    PickInit = "folder.init",
    PickSubfolder = "folder.subdir",
    PickCancel = "folder.cancel",
    InputStage = "input.title",
    KeysInput = "keys.input",
    PickPlaybook = "pick.playbook",
    SamePlaybook = "pick.same",
    RulesTitle = "rules.title",
    RulesOfRepository = "rules.of_repository",
    NoRules = "rules.none",
    KeysRules = "keys.rules",
    RuleNames = "rules.names",
    RuleUnused = "rules.unused",
    RuleTraps = "rules.traps",
    RuleDebug = "rules.debug",
    RuleLeftovers = "rules.leftovers",
    RuleTypes = "rules.types",
    RuleLayers = "rules.layers",
    RuleLint = "rules.lint",
    RuleWarns = "rules.warns",
    RuleNotRun = "rules.not_run",
    CheckWeakened = "check.gate_weakening",
    CheckRatchet = "check.ratchet_regressed",
    CheckLint = "check.lint",
    CheckUnused = "check.unused",
    CheckTypes = "check.typecheck",
    CheckLayers = "check.import_boundary",
    ProofUnverified = "finish.proof.unverified",
    NotGiven = "finish.not_given",
    DiffTitle = "finish.diff.title",
    DiffFailed = "finish.diff.failed",
    DiffEmpty = "finish.diff.empty",
    DiffCut = "finish.diff.cut",
    DiffNoText = "finish.diff.no_text",
    DiffFiles = "finish.diff.files",
    PickCopy = "finish.copy.title",
    Copied = "copied",
    CopyByHand = "copy_by_hand",
    PictureOpened = "finish.picture.opened",
    PicturePath = "finish.picture.path",
    KeysDiff = "keys.diff",
    WaitDecision = "wait.decision",
    CardsMerged = "run.merged",
    CardsRunning = "run.running",
    CardsHeld = "run.held",
    DecideNow = "run.decide_now",
    NothingToDecide = "run.nothing",
    Interrupted = "run.interrupted",
    Resumed = "run.resumed",
    Dependents = "run.dependents",
    LastChange = "run.last_change",
    FailureLog = "run.failure_log",
    JudgeNotes = "run.judge_notes",
    AiGuess = "run.ai_guess",
    AiAsked = "run.ai_asked",
    AiHint = "run.ai_hint",
    AiBased = "run.ai_based",
    EditFirst = "run.edit_first",
    PremiseReview = "run.premise_review",
    Premise = "run.premise",
    Evidence = "run.evidence",
    Proposal = "run.proposal",
    Replan = "run.replan",
    Weakens = "run.weakens",
    AskHint = "ask.hint",
    KeysRunning = "keys.running",
    MenuTitle = "menu.title",
    MenuAuto = "menu.auto",
    MenuAutoWhat = "menu.auto_what",
    MenuReview = "menu.review",
    MenuReviewWhat = "menu.review_what",
    MenuEventsWhat = "menu.events_what",
    MenuCancelWhat = "menu.cancel_what",
    PickAnswer = "run.pick_answer",
    HoldFailed = "run.hold_failed",
    OwnFix = "run.own_fix",
    KeysHold = "keys.hold",
    Workspace = "run.workspace",
    Tries = "run.tries",
    Finish = "finish.title",
    WaitFinish = "wait.finish",
    WaitSeed = "wait.seed",
    BriefLoading = "finish.loading",
    BriefFailed = "finish.failed",
    NoProof = "finish.no_proof",
    ProofPass = "finish.proof.pass",
    ProofFail = "finish.proof.fail",
    ProofNotRun = "finish.proof.not_run",
    ProofFlaky = "finish.proof.flaky",
    ProofRequired = "finish.proof.required",
    Unexercised = "finish.proof.unexercised",
    Baseline = "finish.metric.baseline",
    NoiseBand = "finish.metric.noise",
    WithinNoise = "finish.metric.within",
    BeyondNoise = "finish.metric.beyond",
    OneWayChanges = "finish.one_way",
    OneWayApproved = "finish.one_way_approved",
    OneWayDb = "one_way.db_migration",
    OneWayApi = "one_way.public_api",
    OneWayDependency = "one_way.dependency_major",
    OneWayFormat = "one_way.data_format",
    OneWayAccess = "one_way.auth_permission",
    OneWayDestroys = "one_way.destructive_data",
    OneWayLicense = "one_way.license",
    OneWayRelease = "one_way.ci_release",
    OneWayUnread = "one_way.unread",
    SystemOrch = "run.system.orch",
    SystemYou = "run.system.you",
    Results = "finish.results",
    CardsDone = "finish.cards",
    ChecksPassed = "finish.checks_passed",
    Merges = "finish.merges",
    Minutes = "finish.minutes",
    ModelsUsed = "finish.models",
    Pairs = "finish.pairs",
    Pair = "finish.pair",
    Attempts = "finish.attempts",
    Verdicts = "finish.verdicts",
    LimitUse = "finish.limits",
    VerifyShare = "finish.verify_share",
    ShareTarget = "finish.share.target",
    ShareActual = "finish.share.actual",
    NotKnown = "finish.not_known",
    TryIt = "finish.try_it",
    SmokeOk = "finish.smoke.ok",
    SmokeFailed = "finish.smoke.failed",
    TrustedBase = "finish.trusted_base",
    AcceptanceTests = "finish.acceptance",
    Judges = "finish.judges",
    Amendments = "finish.amendments",
    Lessons = "finish.lessons",
    IdleRules = "finish.idle_rules",
    MyRepo = "finish.my_repo",
    ChangedCode = "finish.changed_code",
    ChangeSize = "finish.change_size",
    Remarks = "finish.remarks",
    RemarkHigh = "finish.remark.high",
    RemarkMedium = "finish.remark.medium",
    RemarkLow = "finish.remark.low",
    NotLanded = "finish.landing.not_landed",
    LandingNow = "finish.landing.landing",
    Landed = "finish.landing.landed",
    LandFailed = "finish.landing.failed",
    LandReverted = "finish.landing.reverted",
    FullText = "finish.full_text",
    NoFullText = "finish.no_full_text",
    TextFailed = "finish.text_failed",
    PickLanding = "finish.pick.landing",
    OnlySeed = "finish.only_seed",
    PickUndo = "finish.pick.undo",
    LandAgainWhat = "finish.what.again",
    LandBranchWhat = "finish.what.branch",
    LandMainWhat = "finish.what.main",
    LandDraftWhat = "finish.what.draft_pr",
    DraftWaits = "finish.draft_pr.waits",
    PickPush = "finish.pick.push",
    DraftNoRemote = "finish.draft_pr.no_remote",
    DraftFolderConfig = "finish.draft_pr.folder_config",
    DraftNoGh = "finish.draft_pr.no_gh",
    DraftNoLogin = "finish.draft_pr.no_login",
    DraftNoAccess = "finish.draft_pr.no_access",
    DraftNoPush = "finish.draft_pr.no_push",
    DraftOneJudge = "finish.draft_pr.one_judge",
    DraftNotReady = "finish.draft_pr.not_ready",
    DraftChanged = "finish.draft_pr.changed",
    DraftNoBase = "finish.draft_pr.no_base",
    DraftBranchTaken = "finish.draft_pr.branch_taken",
    DraftPushFailed = "finish.draft_pr.push_failed",
    DraftPrFailed = "finish.draft_pr.pr_failed",
    RemoteStays = "finish.remote_stays",
    Publish = "se4.approve",
    KeepPrivate = "se4.reject",
    EveryoneReads = "se4.everyone_reads",
    KeepPrivateWhat = "se4.reject_what",
    UndoLastWhat = "finish.what.undo_last",
    UndoLast = "finish.undo_last",
    UndoGoalWhat = "finish.what.undo_goal",
    KeysFinish = "keys.finish",
    KeysPick = "keys.pick",
    KeysFullText = "keys.full_text",
    Intake = "intake",
    MakingQuestions = "making_questions",
    PlaybookGuess = "playbook_guess",
    NoGoalYet = "no_goal_yet",
    MakingBlueprint = "making_blueprint",
    DesignFailed = "design_failed",
    DesignBelow = "design_below",
    DesignAgain = "design_again",
    MakingPlan = "making_plan",
    MakingReady = "making_ready",
    Elapsed = "elapsed",
    LeftUnknown = "left_unknown",
    TimeLeft = "time_left",
    Overdue = "overdue",
    Estimate = "estimate_now",
    Provisional = "estimate.provisional",
    TierShort = "estimate.short",
    TierMedium = "estimate.medium",
    TierLong = "estimate.long",
    Mins = "minutes",
    FirstTime = "estimate_first",
    ToDemo = "to_demo",
    ToDone = "to_done",
    LimitLine = "limit_name",
    LimitOk = "limit_safety.ok",
    LimitCaution = "limit_safety.caution",
    LimitSpill = "limit_safety.may_spill_api",
    SafetyUnknown = "limit_safety.unknown",
    UsageUnknown = "usage_unknown",
    Recommended = "recommended",
    FreeAnswer = "free_answer",
    AiDecides = "ai_decides",
    Answered = "answered",
    Unanswered = "unanswered",
    RestAi = "rest_ai",
    Violations = "violations",
    Toolchain = "toolchain",
    Packages = "packages",
    Playbook = "playbook",
    Checks = "checks",
    ChangedFiles = "checks_nonexec",
    FailsFirst = "checks_red",
    PinnedTests = "checks_acceptance",
    WholeTest = "checks_full_test",
    Proofs = "proofs",
    Zones = "zones",
    Landing = "landing",
    Reserve = "reserve",
    TimeBox = "time_box",
    OneLanding = "one_landing",
    PublicRemote = "landing_public",
    NoDraftRemote = "landing_no_draft.remote",
    NoDraftGh = "landing_no_draft.gh",
    NoDraftOther = "landing_no_draft.other",
    HandKept = "edit.kept",
    EditorFailed = "edit.failed",
    NothingEdited = "edit.nothing",
    CardsKept = "edit.cards_kept",
    CardsUnread = "edit.cards_unread",
    CardsNotJson = "edit.cards_not_json",
    CardsLeft = "edit.cards_left",
    DesignMoved = "edit.moved",
    DesignMaking = "edit.making",
    DesignLeft = "edit.left",
    FolderClosed = "edit.folder_closed",
    Connected = "connect.done",
    ConnectFailed = "connect.failed",
    ConnectBack = "connect.back",
    FolderElsewhere = "edit.folder_elsewhere",
    Guardrails = "guardrails",
    Skills = "skills",
    Arena = "arena",
    HardToUndo = "hard_to_undo",
    ChangedParts = "changed_parts",
    States = "states",
    Transitions = "transitions",
    Form = "result_form",
    FormWeb = "form.web_app",
    FormCli = "form.cli",
    FormBot = "form.bot",
    FormLibrary = "form.library",
    FormMl = "form.ml_pipeline",
    FormData = "form.data_analysis",
    FormGame = "form.game",
    FormOther = "form.other",
    None = "none",
    OriginHuman = "origin.human",
    OriginDecided = "origin.ai_decided",
    OriginAuto = "origin.ai_auto",
    AiCount = "ai_count",
    ModeReview = "mode.review_important",
    ModeAuto = "mode.auto",
    LandBranch = "landing_target.branch",
    LandDraft = "landing_target.draft_pr",
    LandMain = "landing_target.main",
    Feature = "playbook_kind.feature",
    Prototype = "playbook_kind.prototype",
    Bugfix = "playbook_kind.bugfix",
    Hillclimb = "playbook_kind.hillclimb",
    Gardening = "playbook_kind.gardening",
    StepCanonical = "step.canonical",
    StepSeedTree = "step.seed_tree",
    StepEnvironment = "step.environment",
    StepBaseline = "step.baseline",
    StepSeedCommit = "step.seed_commit",
    StepFolderLand = "step.folder_land",
    AutoConfirm = "auto_confirm",
    AutoStops = "auto_stops",
    AutoWaits = "auto_waits",
    AutoLaunch = "auto_launch",
    LaunchWaits = "launch_waits",
    EngineTurn = "engine_turn",
    MoreBelow = "more_below",
    Unsupported = "unsupported",
    KeysQuestions = "keys.questions",
    KeysBlueprint = "keys.blueprint",
    KeysDesignFailed = "keys.design_failed",
    KeysLaunch = "keys.launch",
    KeysFailure = "keys.failure",
    KeysWait = "keys.wait",
    KeysDraft = "keys.draft",
    KeysRead = "keys.read",
    KeysText = "keys.text",
    KeysDialog = "keys.dialog",
    StopKey = "keys.stop",
    SwitchGoal = "keys.switch",
    OpenGoal = "keys.open",
    RowOpen = "home.row.open",
    RowRead = "home.row.read",
    TimeShort = "time.short",
    TimeMinutes = "time.minutes",
    TimeHours = "time.hours",
    TimeDays = "time.days",
    TimeAgo = "time.ago",
    BannerResumed = "home.banner.resumed",
    BannerInterrupted = "home.banner.interrupted",
    BannerMore = "home.banner.more",
    BannerClose = "home.banner.close",
    Summaries = "summaries.title",
    SummaryAway = "summaries.away",
    SummaryMorning = "summaries.morning",
    SummaryDone = "summaries.goal_done",
    SummaryOther = "summaries.other",
    SummaryUnread = "summaries.unread",
    SummaryPeriod = "summaries.period",
    SummariesNone = "summaries.none",
    SummariesFailed = "summaries.failed",
    SummaryUrgent = "summaries.urgent",
    SummaryHolds = "summaries.holds",
    KeysSummaries = "keys.summaries",
    KeysSummary = "keys.summary",
    KeysOver = "keys.over",
    KeysControl = "keys.control",
    KeysSettings = "keys.settings",
    KeysSetting = "keys.setting",
    KeysSkillsAsk = "keys.skills_ask",
    KeysSkills = "keys.skills",
    Settings = "settings.title",
    SettingsAbout = "settings.about",
    SettingsFailed = "settings.failed",
    ItemCli = "settings.item.cli",
    ItemModels = "settings.item.models",
    ItemApproval = "settings.item.approval",
    ItemRunMode = "settings.item.run_mode",
    ItemLimits = "settings.item.limits",
    ItemLanding = "settings.item.landing",
    ItemScreen = "settings.item.screen",
    ItemQuality = "settings.item.quality",
    WhatApiCap = "settings.what.api_cap",
    WhatApiWhen = "settings.what.api_when",
    WhatParser = "settings.what.parser",
    WhatPins = "settings.what.pins",
    WhatApproval = "settings.what.approval",
    WhatRunMode = "settings.what.run_mode",
    WhatReserve = "settings.what.reserve",
    WhatSaveOrder = "settings.what.save_order",
    WhatFallback = "settings.what.fallback",
    WhatWorkers = "settings.what.workers",
    WhatSkillScan = "settings.what.skill_scan",
    WhatLanding = "settings.what.landing",
    WhatAlerts = "settings.what.alerts",
    WhatLocale = "settings.what.locale",
    WhatMouse = "settings.what.mouse",
    WhatGuardrails = "settings.what.guardrails",
    WhatPremise = "settings.what.premise",
    WhatArena = "settings.what.arena",
    WhatVerifyShare = "settings.what.verify_share",
    SettingLocked = "settings.locked",
    ValueNow = "settings.now",
    NotSet = "settings.not_set",
    NotPinned = "settings.not_pinned",
    LessSafe = "settings.weakens",
    SpendFirst = "settings.spend_first",
    SameValue = "settings.same_value",
    Change = "settings.change",
    Recheck = "settings.recheck",
    Connect = "settings.connect",
    PutToken = "settings.put_token",
    PutAddress = "settings.put_address",
    RunStep = "settings.run_step",
    StepPending = "settings.step_pending",
    StepRunning = "settings.step_running",
    StepOk = "settings.step_ok",
    StepFailed = "settings.step_failed",
    StepSkipped = "settings.step_skipped",
    TurnOn = "settings.turn_on",
    TurnOff = "settings.turn_off",
    RouteOn = "settings.route_on",
    DisplayHere = "settings.display",
    SkillsList = "settings.skills",
    Doctor = "doctor.title",
    DoctorNone = "doctor.none",
    DoctorWhen = "doctor.when",
    DoctorFine = "doctor.fine",
    DoctorClis = "doctor.clis",
    CliMissing = "doctor.missing",
    LoginOk = "doctor.login_ok",
    LoginNotNeeded = "doctor.login_not_needed",
    LoginMissing = "doctor.login_missing",
    LoginExpiring = "doctor.login_expiring",
    LoginUnknown = "doctor.login_unknown",
    CliDetectOnly = "doctor.detect_only",
    CliUntested = "doctor.untested",
    DockerOn = "doctor.docker_on",
    DockerStopped = "doctor.docker_stopped",
    GitOk = "doctor.git_ok",
    GitMissing = "doctor.git_missing",
    SkillsAbout = "my_skills.about",
    SkillsFailed = "my_skills.failed",
    SkillsNone = "my_skills.none",
    SkillConfirmed = "my_skills.confirmed",
    SkillPending = "my_skills.pending",
    SkillChanged = "my_skills.changed",
    SkillOff = "my_skills.off",
    OtherFolder = "my_skills.other_folder",
    NoneChosen = "my_skills.none_chosen",
    ControlFiles = "control.title",
    ControlWhy = "control.why",
    ControlNoPlan = "control.no_plan",
    ControlGone = "control.gone",
    TimeSeconds = "time.seconds",
    PeekTitle = "peek.title",
    PeekEmpty = "peek.empty",
    PeekFailed = "peek.failed",
    PeekEnded = "peek.ended",
    PeekNone = "peek.none",
    PeekFresh = "peek.fresh",
    PeekText = "peek.kind.text",
    PeekTool = "peek.kind.tool",
    PeekResult = "peek.kind.result",
    PeekError = "peek.kind.error",
    PeekRetry = "peek.kind.retry",
    PeekPremise = "peek.mode.premise",
    PeekArena = "peek.mode.arena",
    PeekQuestion = "peek.mode.question",
    PeekEffort = "peek.effort",
    LogTitle = "peek.log.title",
    LogNone = "peek.log.none",
    LogFailed = "peek.log.failed",
    EventsTitle = "events.title",
    EventsNewest = "events.newest",
    EventsOlder = "events.older",
    EventsNone = "events.none",
    EventsFailed = "events.failed",
    EventLog = "events.log",
    EventLogGone = "events.log_gone",
    EventGoalAdded = "events.kind.goal_added",
    EventGoalState = "events.kind.goal_state",
    EventCardAdded = "events.kind.card_added",
    EventCardState = "events.kind.card_state",
    EventAttemptStarted = "events.kind.attempt_started",
    EventAttemptFinished = "events.kind.attempt_finished",
    EventCheckFailed = "events.kind.check_failed",
    EventVerdict = "events.kind.verdict",
    EventMerged = "events.kind.merged",
    EventMergeConflict = "events.kind.merge_conflict",
    EventHeld = "events.kind.held",
    EventUnheld = "events.kind.unheld",
    EventPaused = "events.kind.paused",
    EventResumed = "events.kind.resumed",
    EventStopped = "events.kind.stopped",
    EventRouteOff = "events.kind.route_off",
    EventRouteOn = "events.kind.route_on",
    EventRouteSpent = "events.kind.route_spent",
    EventNoRoom = "events.kind.no_room",
    EventShed = "events.kind.shed",
    EventPolicy = "events.kind.policy",
    EventManager = "events.kind.manager",
    ModelRequested = "model.requested",
    ModelReported = "model.reported",
    ModelServed = "model.served",
    ModelUnsure = "model.unsure",
    ModelMismatch = "model.mismatch",
    KeysPeek = "keys.peek",
    KeysPeekArena = "keys.peek_arena",
    KeysLog = "keys.log",
    CardPeek = "home.card.peek",
    HomeToCards = "home.to_cards",
    HomeToRows = "home.to_rows",
    StopMenu = "stop.menu",
    StopMenuWhat = "stop.what",
    StopEverything = "stop.everything",
    StopCard = "stop.card",
    StopRoute = "stop.route",
    StopVendor = "stop.vendor",
    KeysStop = "keys.stop_menu",
    KeysEvents = "keys.events",
    UndoNone = "undo.none",
    UndoRunning = "undo.running",
    HomePause = "home.pause",
    HomeResume = "home.resume",
    HomeStop = "home.stop",
    HomeSummaries = "home.summaries",
    HomeEvents = "home.events",
    HomeFind = "home.find",
    HomeProgress = "home.progress",
    HelpPick = "help.pick",
    HelpTab = "help.tab",
    HelpEnter = "help.enter",
    HelpRow = "help.row",
    HelpStopAll = "help.stop_all",
    HelpStop = "help.stop",
    HelpMotion = "help.motion",
    HelpPages = "help.pages",
    HelpLog = "help.log",
    HelpBypass = "help.bypass",
    HelpEdit = "help.edit",
    HelpCtrlC = "help.ctrl_c",
    HelpLeave = "help.leave",
    HelpBack = "help.back",
    KeysHelp = "keys.help",
    BadgeNoEngine = "badge.no_engine",
    BadgeStopped = "badge.stopped",
    BadgePaused = "badge.paused",
    JudgeCross = "badge.judge.cross",
    JudgeSame = "badge.judge.same",
    JudgeSingle = "badge.judge.single",
    JudgeNone = "badge.judge.none",
    BadgeMetricOpen = "badge.metric_open",
    WindowWeek = "limit.week",
    WindowHours = "limit.hours",
    LimitExact = "limit.exact",
    LimitAtLeast = "limit.at_least",
    LimitUnknown = "limit.unknown",
    LimitCareful = "limit.careful",
    ReserveKept = "limit.reserve",
    ReserveUnknown = "limit.reserve_unknown",
    Makeup = "makeup.title",
    MakeupWhat = "makeup.what",
    MakeupEngine = "makeup.engine",
    MakeupPlan = "makeup.plan",
    MakeupWork = "makeup.work",
    MakeupIdle = "makeup.idle",
    MakeupJudge = "makeup.judge",
    MakeupShare = "makeup.share",
    MakeupMore = "makeup.more",
    MakeupOrchestrator = "makeup.orchestrator",
    MakeupCommander = "makeup.commander",
    MakeupPlaybooks = "makeup.playbooks",
    MakeupShareTitle = "makeup.share_title",
    MakeupShareLong = "makeup.share_long",
    MakeupStarted = "makeup.started",
    MakeupRunning = "makeup.running",
    MakeupPick = "makeup.pick",
    MakeupSkipped = "makeup.skipped",
    MakeupNoRoles = "makeup.no_roles",
    GoalModels = "models.goal",
    GoalModelsAbout = "models.goal_about",
    ModelsNow = "models.now",
    ModelsThen = "models.then",
    ModelsAfter = "models.after",
    ModelsPreset = "models.presets",
    ModelsVendors = "models.vendors",
    ModelsPins = "models.pins",
    ModelsAuto = "models.auto",
    ModelsNoKeys = "models.no_keys",
    ModelsUnchanged = "models.unchanged",
    ModelsFailed = "models.failed",
    ModelsLastCompany = "models.last_company",
    PresetFast = "models.preset.fast",
    PresetFastWhat = "models.preset.fast_what",
    PresetBalanced = "models.preset.balanced",
    PresetBalancedWhat = "models.preset.balanced_what",
    PresetBest = "models.preset.best",
    PresetBestWhat = "models.preset.best_what",
    PresetSave = "models.preset.save",
    PresetSaveWhat = "models.preset.save_what",
    SameCompany = "models.same_company",
    PinLetGo = "models.pin_let_go",
    SettingsPinLetGo = "models.settings_pin_let_go",
    PlanModels = "models.plan",
    PlanModelsAbout = "models.plan_about",
    PlanStarted = "models.plan_started",
    NoModelNow = "models.none_now",
    CardModel = "models.card",
    CardModelAbout = "models.card_about",
    ModelNextTry = "models.next_try",
    ModelNotNow = "models.not_now",
    DifficultyEasy = "models.difficulty.easy",
    DifficultyMedium = "models.difficulty.medium",
    DifficultyHard = "models.difficulty.hard",
    RoleChore = "makeup.role.chore",
    MenuModelsWhat = "menu.models_what",
    StallPicked = "run.stall.picked",
    StallJudge = "run.stall.judge",
    KeysPlanModels = "keys.plan_models",
    KeysCardModel = "keys.card_model",
    KeysGoalModels = "keys.goal_models",
    RolePlan = "makeup.role.plan",
    RoleTest = "makeup.role.test",
    RoleBuild = "makeup.role.build",
    RoleVerify = "makeup.role.verify",
    CommanderNotYet = "commander.not_yet",
    CommanderRules = "commander.rules",
    CommanderOff = "commander.off",
    CommanderStarting = "commander.starting",
    CommanderOn = "commander.on",
    CommanderReplacing = "commander.replacing",
    CommanderGone = "commander.gone",
    LeaseHeld = "lease.held",
    LeaseReleased = "lease.released",
    LeaseLost = "lease.lost",
    KeysMakeup = "keys.makeup",
    ExitTitle = "exit.title",
    ExitBackground = "exit.background",
    ExitPause = "exit.pause",
    ExitStop = "exit.stop",
    ExitWaits = "exit.waits",
    ExitHint = "exit.hint",
    ExitUnclear = "exit.unclear",
    KeysExit = "keys.exit",
    FocusKeys = "focus.keys",
    FocusText = "focus.text",
    AliasHint = "focus.alias_hint",
    MouseIsOff = "mouse.is_off",
    MouseOff = "mouse.off",
    MouseOn = "mouse.on",
    MouseFailed = "mouse.failed",
    CopiedChars = "copy.chars",
    CopySelected = "copy.selected",
    Chip = "chip.label",
    ChipKeys = "chip.keys",
    EditorCancelled = "chip.editor_cancelled",
    Palette = "palette.title",
    PaletteNone = "palette.none",
    PaletteBusy = "palette.busy",
    KeysPalette = "keys.palette",
    CmdStop = "palette.stop",
    CmdPause = "palette.pause",
    CmdGoals = "palette.goals",
    CmdMakeup = "palette.makeup",
    CmdSettings = "palette.settings",
    CmdSummaries = "palette.summaries",
    CmdEvents = "palette.events",
    CmdUndo = "palette.undo",
    CmdQuit = "palette.quit",
    CmdHelp = "palette.help",
    CmdInput = "palette.input",
    CmdMouse = "palette.mouse",
    CmdLog = "palette.log",
    HomeHalted = "home.halted",
    HomeMerged = "home.merged",
    HomeEngine = "home.engine_is",
    HomeOffline = "home.offline",
    HomeHidden = "home.hidden",
    HomeKeysOffline = "home.keys.offline",
    HomeNoCards = "home.no_cards",
    HomeCardsOff = "home.cards_off",
    HomeStopped = "home.stopped",
    NoBlocker = "blockers.none",
    Blockers = "blockers.title",
    SeeKey = "home.keys.see",
    HomeSelect = "home.keys.select",
    HomeCardsKey = "home.keys.cards",
    KeySettings = "home.keys.settings",
    KeyBlockers = "home.keys.blockers",
    KeyHelp = "home.keys.help",
    KeyQuit = "home.keys.quit",
    HomeChosen = "home.chosen",
    HeldMark = "home.held_mark",
    HomeNoDecision = "home.no_decision",
    HomeOnlyView = "home.only_view",
    HomeMixed = "home.mixed",
    HomeDecisions = "home.decisions",
    HomeDecisionsShort = "home.decisions_short",
    HomeNuri = "home.nuri",
    HomeNow = "home.now",
    HomeCounts = "home.counts",
    HomeCountsShort = "home.counts_short",
    HomeBlockers = "home.blockers",
    CueStopped = "home.cue.stopped",
    CueReason = "home.cue.reason",
    CueNone = "home.cue.none",
    CueBlocked = "home.cue.blocked",
    HomeYourTurn = "home.your_turn",
    HomeReadOnly = "home.read_only",
    HomeCounted = "home.counted",
    MarkFyi = "home.mark.fyi",
    MarkAsk = "home.mark.ask",
    HomeReview = "home.keys.review",
    HomeCards = "home.cards",
    HomeState = "home.state",
    HomeColumns = "home.columns",
    HomeSteps = "home.steps",
    HomeStep = "home.step",
    Memory = "home.memory",
    HomeLegend = "home.legend",
    HomeAgents = "home.agents",
    MemNone = "memory.none",
    MemRead = "memory.read",
    MemNotRead = "memory.not_read",
    MemUnsure = "memory.unsure",
    MemUnsureShort = "memory.unsure_short",
    MemHostOnly = "memory.host_only",
    MemThisHost = "memory.this_host",
    MemMeasured = "memory.measured",
    MemHost = "memory.host",
    MemShort = "memory.short",
    MemUnread = "memory.unread",
    MemHostShort = "memory.host_short",
    MemEmpty = "memory.empty",
    MemDetails = "memory.details",
    MemFootprint = "memory.footprint",
    MemStale = "memory.stale",
    MemDiffers = "memory.differs",
    MemFree = "memory.free",
    MemFreeUnknown = "memory.free_unknown",
    PressureNormal = "memory.pressure.normal",
    PressureWarn = "memory.pressure.warn",
    PressureCritical = "memory.pressure.critical",
    EcoSystem = "kind.ecosystem.system",
    EcoUnknown = "kind.ecosystem.unknown",
    KindResumeAll = "kind.resume_all",
    KindResumePause = "kind.resume_pause",
    KindResumeScope = "kind.resume_scope",
    KindUnhold = "kind.unhold",
    KindPackageAdd = "kind.package_add",
    KindPackageUp = "kind.package_up",
    KindPackageOut = "kind.package_out",
    KindPackage = "kind.package",
    KindOneWay = "kind.one_way",
    KindProof = "kind.proof",
    KindHillclimb = "kind.hillclimb",
    KindPhase0 = "kind.phase0",
    KindPrep = "kind.prep",
    KindPlan = "kind.plan",
    KindOutside = "kind.outside",
    KindAccount = "kind.account",
    KindNoRoute = "kind.no_route",
    KindNoCross = "kind.no_cross",
    KindBaseline = "kind.baseline",
    KindCli = "kind.cli",
    KindControl = "kind.control",
    KindConfirm = "kind.confirm",
    KindArena = "kind.arena",
    KindLanding = "kind.landing",
    FieldPaths = "field.paths",
    FieldRisk = "field.risk",
    FieldUndo = "field.undo",
    FieldJudge = "field.judge",
    FieldRequest = "field.request",
    FieldReason = "field.reason",
    FieldCommand = "field.command",
    FieldCard = "field.card",
    FieldHold = "field.hold",
    WhyStrikes = "field.why.strikes",
    WhyBlocked = "field.why.blocked",
    WhyOverlap = "field.why.overlap",
    WhyOneWay = "field.why.one_way",
    WhyUndone = "field.why.undone",
    WhyInfra = "field.why.infra",
    WhyOther = "field.why.other",
    RiskOneWay = "risk.one_way",
    RiskHigh = "risk.high",
    RiskWarn = "risk.warn",
    RiskOther = "risk.other",
    StageUnknown = "home.stage_unknown",
    WaitsEnv = "home.waits_env",
    ActUnhold = "blockers.unhold",
    ActResume = "blockers.resume",
    DecisionNo = "blockers.decision",
    EngineAllStopped = "home.engine.all_stopped",
    EngineIsPaused = "home.engine.paused",
    EngineIsStarting = "home.engine.starting",
    EngineIsDegraded = "home.engine.degraded",
    EngineOffline = "home.engine.offline",
    EngineUnknown = "home.engine.unknown",
    GoalIntake = "home.goal.intake",
    GoalAsking = "home.goal.asking",
    GoalBlueprint = "home.goal.blueprint",
    GoalPreparing = "home.goal.preparing",
    GoalPrepFailed = "home.goal.prep_failed",
    GoalPlanning = "home.goal.planning",
    GoalLaunching = "home.goal.launching",
    GoalBriefing = "home.goal.briefing",
    GoalLanded = "home.goal.landed",
    GoalDone = "home.goal.done",
    GoalSeed = "home.goal.seed",
    GoalCancelled = "home.goal.cancelled",
    GoalInterrupted = "home.goal.interrupted",
    GoalLands = "home.goal.lands",
    UsedExact = "limits.exact",
    UsedAtLeast = "limits.at_least",
    UsedUnknown = "limits.unknown",
    WindowUnknown = "limits.window_unknown",
    ResetsIn = "limits.resets_in",
    ResetPast = "limits.reset_past",
    ResetUnknown = "limits.reset_unknown",
    SeenAgo = "limits.seen_ago",
    NeverSeen = "limits.never_seen",
    ReviewHeld = "review.held",
    ReviewDecision = "review.decision",
    ReviewWaits = "review.waits",
    ReviewMore = "review.more",
    ReviewReadOnly = "review.read_only",
    ReviewKeys = "review.keys",
    BlockersCount = "blockers.count",
    BlockersOffline = "blockers.offline",
    BlockersWaiting = "blockers.waiting",
    BlockersQueue = "blockers.queue",
    BlockersSignal = "blockers.signal",
    BlockersMemory = "blockers.memory",
    BlockersHosts = "blockers.hosts",
    BlockersGoalCards = "blockers.goal_cards",
    BlockersNoGoal = "blockers.no_goal",
    BlockersLimits = "blockers.limits",
    BlockersNoLimits = "blockers.no_limits",
    BlockersMore = "blockers.more",
    BlockersKeysReview = "blockers.keys.review",
    BlockersKeysHome = "blockers.keys.home",
    BlockersKeys = "blockers.keys.close",
    LinkNoStatus = "link.no_status",
    LinkInvalid = "link.invalid",
    LinkOff = "link.off",
    LinkBusy = "link.busy",
    LinkTooLarge = "link.too_large",
    LinkInternal = "link.internal",
    LinkMap = "link.map",
    LinkLate = "link.late",
    LinkVersion = "link.version",
    WidenWindow = "home.widen",
    WidenQuit = "home.widen_quit",
    TagOffline = "home.tag.offline",
    ReviewPage = "review.page",
    BlockersPage = "blockers.page",
    WaitQuestions = "wait.questions",
    WaitGoal = "wait.goal",
    WaitBlueprint = "wait.blueprint",
    WaitFailure = "wait.failure",
    WaitLaunch = "wait.launch",
    InProgress = "wait.none",
    AskDiscard = "ask.discard",
    AskSeedOnly = "ask.seed_only",
    AskCancel = "ask.cancel",
    HumanOnly = "human_only",
    AskAnswer = "ask.answer",
    AskRevise = "ask.revise",
    Sending = "sending",
    Settling = "settling",
    Done = "result.done",
    Rejected = "result.rejected",
    Stale = "result.stale",
    Unknown = "result.unknown",
    NoAnswer = "result.no_answer",
    Late = "result.late",
    NewState = "result.new_state",
    Received = "result.received",
    FeedbackReceived = "result.feedback_received",
    Changed = "result.changed",
    TypedAhead = "result.typed_ahead",
    LineWaits = "result.line_waits",
    RowHidden = "result.row_hidden",
    RowUnread = "result.row_unread",
    PasteDropped = "result.paste_dropped",
    NotNow = "result.not_now",
    Expired = "result.expired",
    Cancelled = "result.cancelled",
    NoRights = "result.no_rights",
    Empty = "result.empty",
    TooLong = "result.too_long",
    Masked = "result.masked",
    DraftDropped = "result.draft_dropped",
    RowGone = "result.row_gone",
    MovedOn = "result.moved_on",
    StopSent = "stop.sent",
    StopDone = "stop.done",
    StopUnsent = "stop.unsent",
    StopUnknown = "stop.unknown",
    AskStopAll = "ask.stop_all",
    AskRunning = "ask.running",
    AskStop = "ask.stop",
    AskPause = "ask.pause",
    AskResumeAll = "ask.resume_all",
    AskResume = "ask.resume",
    AskNewGoal = "ask.goal",
    NotHeld = "not_held",
    NothingStopped = "nothing_stopped",
    StoppedInPart = "stopped_in_part",
    RepoAsBefore = "repo_as_before",
    AskResumeRepo = "ask.resume_repo",
    NoRouteLogin = "no_route_login",
    LostLogin = "lost_login",
    StallEnvironment = "run.stall.environment",
    StallImplementation = "run.stall.implementation",
    StallCard = "run.stall.card",
    StallOrder = "run.stall.order",
    StallPerson = "run.stall.person",
    StallPaused = "run.stall.paused",
    StallGoal = "run.stall.goal_not_active",
    StallRetry = "run.stall.retry",
    StallRetryPast = "run.stall.retry_past",
    StallDependency = "run.stall.dependency",
    StallAwaitsBuild = "run.stall.awaits_build",
    StallNoBuild = "run.stall.no_build",
    StallLineage = "run.stall.lineage_held",
    StallBehind = "run.stall.behind",
    StallNoRoute = "run.stall.no_route",
    StallQueueFull = "run.stall.merge_queue_full",
    StallWorkerLimit = "run.stall.worker_limit",
    StallMacOff = "run.stall.mac_off",
    StallOneWay = "run.stall.one_way_review",
    StallUndoChecks = "run.stall.undo_checks",
    StallCheck = "run.stall.environment_check_failed",
    StallBaseline = "run.stall.baseline_unusable",
    StallWorker = "run.stall.worker_unavailable",
    StallAdmission = "run.stall.admission",
    StallUnreadable = "run.stall.unreadable",
    StallLease = "run.stall.lease_lost",
    StallSkipped = "run.stall.dependency_skipped",
    StallQueueStopped = "run.stall.merge_queue_stopped",
    StallRepoChanged = "run.stall.repo_changed",
    StallOneModel = "run.stall.no_cross_verifier",
    FirstTitle = "first.title",
    FirstLooking = "first.looking",
    FirstStarting = "first.starting",
    FirstWait = "first.wait",
    FirstFound = "first.found",
    FirstLoggedIn = "first.logged_in",
    FirstLoginNeeded = "first.login_needed",
    FirstLoginUnknown = "first.login_unknown",
    FirstNotYet = "first.not_yet",
    FirstLeftOut = "first.left_out",
    FirstRoles = "first.roles",
    FirstCross = "first.cross_vendor",
    FirstSameVendor = "first.same_vendor",
    FirstPlan = "first.role.plan",
    FirstTest = "first.role.test",
    FirstBuild = "first.role.build",
    FirstVerify = "first.role.verify",
    FirstChore = "first.role.chore",
    FirstNoRoles = "first.no_roles",
    FirstFix = "first.fix",
    FirstMakes = "first.makes",
    FirstState = "first.state",
    FirstConfig = "first.config",
    FirstFolder = "first.folder",
    FirstPython = "first.python",
    FirstChoose = "first.choose",
    FirstChooseNote = "first.choose_note",
    FirstMore = "first.more",
    LookTitle = "look.title",
    LookFolds = "look.folds",
    LookDefault = "look.preset.default",
    LookFocus = "look.preset.focus",
    LookRoomy = "look.preset.roomy",
    LookAll = "look.preset.all",
    LookOwn = "look.preset.own",
    LookCharacter = "look.character",
    LookCharacterHint = "look.character_hint",
    LookAnimate = "look.animate",
    LookAnimateHint = "look.animate_hint",
    LookGoals = "look.goals",
    LookGoalsHint = "look.goals_hint",
    LookExpanded = "look.expanded",
    LookExpandedHint = "look.expanded_hint",
    LookDetails = "look.details",
    LookDetailsHint = "look.details_hint",
    LookTimeline = "look.timeline",
    LookTimelineHint = "look.timeline_hint",
    LookLegend = "look.legend",
    LookLegendHint = "look.legend_hint",
    LookMemory = "look.memory",
    LookMemoryHint = "look.memory_hint",
    LookBlockers = "look.blockers",
    LookBlockersHint = "look.blockers_hint",
    LookFolded = "look.folded",
    LookOn = "look.on",
    LookOff = "look.off",
    LookNoCards = "look.no_cards",
    LookNoCharacter = "look.no_character",
    LookWhenRoom = "look.when_room",
    LookSpacing = "look.spacing",
    LookSpacingSmall = "look.spacing_small",
    LookAuto = "look.spacing_auto",
    LookAutoHint = "look.spacing_auto_hint",
    LookCompact = "look.spacing_compact",
    LookCompactHint = "look.spacing_compact_hint",
    LookWide = "look.spacing_wide",
    LookWideHint = "look.spacing_wide_hint",
    LookKeys = "look.keys",
    LookKeysSmall = "look.keys_small",
    LookBadJson = "look.bad.json",
    LookBadVersion = "look.bad.version",
    LookBadDensity = "look.bad.density",
    LookBadSwitch = "look.bad.switch",
    LookBadField = "look.bad.field",
    LookNoSave = "look.no_save",
    LookNoHome = "look.bad.home",
    LookInCheckout = "look.bad.checkout",
    LookBadFolder = "look.bad.folder",
    LookBadFile = "look.bad.file",
    LookChanged = "look.changed",
    LookNoTerminal = "look.no_terminal",
    FirstKeysLook = "first.keys.look",
    FirstKeysPick = "first.keys.pick",
    FirstKeys = "first.keys.start",
    FirstKeysNoRoute = "first.keys.no_route",
    FirstKeysReady = "first.keys.ready",
    FirstKeysNoCli = "first.keys.no_cli",
    FirstKeysFix = "first.keys.fix",
    FirstKeysChoose = "first.keys.choose",
}

impl ScreenText {
    pub fn text(self, locale: Locale) -> &'static str {
        localized(locale, self.key())
    }

    /// The text with its `{name}` places filled. The values are never scanned again, so clean
    /// them first and nothing in them can add a place.
    pub(crate) fn fill(self, locale: Locale, values: &[(&str, &str)]) -> String {
        let (mut out, mut rest) = (String::new(), self.text(locale));
        while let Some((before, name, after)) = rest
            .split_once('{')
            .and_then(|(before, rest)| rest.split_once('}').map(|(n, a)| (before, n, a)))
        {
            out.push_str(before);
            let value = values.iter().find(|(own, _)| *own == name);
            debug_assert!(value.is_some(), "{self:?} has no value for {name}");
            out.push_str(value.map_or("", |(_, value)| value));
            rest = after;
        }
        out + rest
    }
}

/// An interpolated message is a sequence of literals and typed values. Renderers must keep
/// text origins and truncation markers, even when the text looks like another placeholder.
#[derive(Debug, PartialEq)]
pub enum Part<'a> {
    Literal(&'static str),
    /// Engine facts only (§27.12). Use `format_value` for display. Worker and model
    /// text must come through `Text` so the renderer can preserve its provenance.
    Value(&'a Scalar),
    Text(&'a DisplayText),
}

/// Render engine facts without quotes or grouping. An absent optional value
/// occupies no space in the surrounding text.
pub fn format_value(value: &Scalar) -> Cow<'_, str> {
    match value {
        Scalar::Null => Cow::Borrowed(""),
        Scalar::Str(s) => Cow::Borrowed(s),
        Scalar::Int(n) => Cow::Owned(n.to_string()),
        Scalar::Float(n) => Cow::Owned(n.to_string()),
        Scalar::Bool(b) => Cow::Borrowed(if *b { "true" } else { "false" }),
    }
}

/// Only the original template is scanned. No attribute, index or formatting expressions.
fn substitute<'a>(
    mut source: &'static str,
    mut resolve: impl FnMut(&'static str) -> Option<Part<'a>>,
) -> Option<Vec<Part<'a>>> {
    let mut parts = Vec::new();
    while let Some(start) = source.find(['{', '}']) {
        if start > 0 {
            parts.push(Part::Literal(&source[..start]));
        }
        let (name, rest) = source[start..].strip_prefix('{')?.split_once('}')?;
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return None;
        }
        parts.push(resolve(name)?);
        source = rest;
    }
    if !source.is_empty() {
        parts.push(Part::Literal(source));
    }
    Some(parts)
}

/// Reject missing, extra or misclassified arguments, including ones omitted by the wording.
pub fn message(locale: Locale, msg: &MessageRef) -> Option<Vec<Part<'_>>> {
    let key = msg.key;
    if !msg
        .args
        .keys()
        .map(String::as_str)
        .eq(key.args().iter().copied())
        || !msg
            .text_args
            .keys()
            .map(String::as_str)
            .eq(key.text_args().iter().copied())
    {
        return None;
    }
    substitute(template(locale, key), |name| {
        msg.args
            .get(name)
            .map(Part::Value)
            .or_else(|| msg.text_args.get(name).map(Part::Text))
    })
}

/// Labels on actions and choices can only contain engine values (§27.12).
pub fn label(locale: Locale, msg: &PlainMessageRef) -> Option<Vec<Part<'_>>> {
    if !msg.key.text_args().is_empty()
        || !msg
            .args
            .keys()
            .map(String::as_str)
            .eq(msg.key.args().iter().copied())
    {
        return None;
    }
    substitute(template(locale, msg.key), |name| {
        msg.args.get(name).map(Part::Value)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// Keys owned by the TUI. They live under `ui.*`, which no `MessageKey` may use (§26.5).
    fn tui_keys() -> impl Iterator<Item = &'static str> {
        std::iter::once(NO_REPORT)
            .chain(SOURCES)
            .chain(ScreenText::ALL.iter().map(|text| text.key()))
    }

    fn placeholders(key: MessageKey, text: &'static str) -> Option<BTreeSet<&'static str>> {
        let mut names = BTreeSet::new();
        substitute(text, |name| {
            if name == "vendor" || !(key.args().contains(&name) || key.text_args().contains(&name))
            {
                return None;
            }
            names.insert(name);
            Some(Part::Literal(name))
        })?;
        Some(names)
    }

    #[test]
    fn approval_uses_the_requested_language() {
        let msg = MessageRef {
            key: MessageKey::ActionOneWayApproveLabel,
            args: BTreeMap::new(),
            text_args: BTreeMap::new(),
        };
        for (locale, expected) in [(Locale::Ko, "병합 허락"), (Locale::En, "Allow merge")] {
            assert_eq!(message(locale, &msg), Some(vec![Part::Literal(expected)]));
        }
    }

    #[test]
    fn engine_values_keep_their_spelling_without_a_null_placeholder() {
        for (value, expected) in [
            (Scalar::Null, ""),
            (Scalar::Str("001".into()), "001"),
            (Scalar::Int(-12), "-12"),
            (Scalar::Float(1.25), "1.25"),
            (Scalar::Bool(true), "true"),
            (Scalar::Bool(false), "false"),
        ] {
            assert_eq!(format_value(&value), expected);
        }
    }

    #[test]
    fn all_package_actions_keep_worker_text_and_distinguish_the_operation() {
        for (key, ko, en) in [
            (
                MessageKey::TodoPackageRequestTitle,
                "추가 요청",
                "addition requested",
            ),
            (
                MessageKey::TodoPackageRequestUpgradeTitle,
                "버전 올림 요청",
                "upgrade requested",
            ),
            (
                MessageKey::TodoPackageRequestRemoveTitle,
                "제거 요청",
                "removal requested",
            ),
            (
                MessageKey::TodoPackageAutoInstalledTitle,
                "자동 설치",
                "installed automatically",
            ),
            (
                MessageKey::TodoPackageAutoInstalledUpgradeTitle,
                "자동 버전 올림",
                "upgraded automatically",
            ),
            (
                MessageKey::TodoPackageAutoInstalledRemoveTitle,
                "자동 제거",
                "removed automatically",
            ),
        ] {
            for (locale, expected) in [(Locale::Ko, ko), (Locale::En, en)] {
                let package = DisplayText::new("example@{card_id}", TextOrigin::Worker);
                let msg = MessageRef {
                    key,
                    args: BTreeMap::from([("card_id".into(), Scalar::Str("C00001".into()))]),
                    text_args: BTreeMap::from([("package".into(), package.clone())]),
                };
                let parts = message(locale, &msg).unwrap();
                assert!(parts.contains(&Part::Text(&package)));
                assert!(parts.contains(&Part::Value(&msg.args["card_id"])));
                assert!(
                    template(locale, key).contains(expected),
                    "{locale:?} {key:?}"
                );
            }
        }
    }

    #[test]
    fn default_branch_names_are_human_text_even_when_they_look_like_placeholders() {
        for key in [
            MessageKey::ConfirmLandingMain,
            MessageKey::BriefLandingDoneMain,
            MessageKey::BriefItemLandedMain,
        ] {
            let branch = DisplayText::new("release/{commits}", TextOrigin::Human);
            let msg = MessageRef {
                key,
                args: key
                    .args()
                    .iter()
                    .map(|&name| (name.to_owned(), Scalar::Int(2)))
                    .collect(),
                text_args: BTreeMap::from([("branch".into(), branch.clone())]),
            };
            for locale in Locale::ALL {
                let parts = message(locale, &msg).unwrap();
                assert!(parts.contains(&Part::Text(&branch)));
            }
        }
    }

    #[test]
    fn a_submission_format_mismatch_has_its_own_wording() {
        for (locale, accepted, rejected) in [
            (Locale::Ko, "형식 맞음", "형식 안 맞음"),
            (Locale::En, "Format OK", "Wrong format"),
        ] {
            let ok = template(locale, MessageKey::ProofTitleLimitCheckSubmission);
            let bad = template(locale, MessageKey::ProofTitleLimitCheckFormatMismatch);
            assert!(
                ok.contains(accepted) && !ok.contains(rejected),
                "{locale:?}"
            );
            assert!(
                bad.contains(rejected) && !bad.contains(accepted),
                "{locale:?}"
            );
            assert!(ok.contains("{file}") && bad.contains("{file}"));
        }
    }

    #[test]
    fn both_catalogs_match_the_contract_and_each_other() {
        // A list, not a set: a contract key equal to a TUI key must fail here, not collapse.
        let mut expected: Vec<_> = MessageKey::ALL
            .iter()
            .map(|key| key.as_str())
            .chain(tui_keys())
            .collect();
        expected.sort_unstable();
        for pair in expected.windows(2) {
            assert_ne!(pair[0], pair[1], "duplicate message key");
        }
        for catalog in [&*KO, &*EN] {
            let actual: Vec<_> = catalog.keys().map(String::as_str).collect();
            assert_eq!(actual, expected);
        }
        for key in MessageKey::ALL {
            let names = |locale| {
                placeholders(key, template(locale, key))
                    .unwrap_or_else(|| panic!("invalid placeholders: {locale:?} {key:?}"))
            };
            assert_eq!(names(Locale::Ko), names(Locale::En), "{key:?}");
        }
    }

    #[test]
    fn the_places_of_a_screen_text_are_the_same_in_both_languages() {
        for text in ScreenText::ALL {
            let names = |locale| -> BTreeSet<_> {
                let mut parts = text.text(locale).split('{');
                parts.next();
                parts
                    .map(|p| p.split_once('}').expect("closed").0)
                    .collect()
            };
            assert_eq!(names(Locale::Ko), names(Locale::En), "{text:?}");
        }
        let time = [("d", "{h}"), ("h", "3")];
        assert_eq!(ScreenText::TimeDays.fill(Locale::En, &time), "{h} d 3 h");
    }

    #[test]
    fn contract_keys_never_use_the_tui_namespace() {
        for key in tui_keys() {
            assert!(key.starts_with("ui."), "{key}");
        }
        for key in MessageKey::ALL {
            let name = key.as_str();
            assert!(!name.starts_with("ui."), "{key:?} uses the TUI-only ui.*");
            assert!(
                !tui_keys().any(|ui| ui == name),
                "{key:?} collides with a TUI key"
            );
        }
    }

    #[test]
    fn the_revert_notice_shows_the_branch_once_as_a_value() {
        // The value looks like the placeholder; it must stay a value and never be re-expanded.
        let msg = MessageRef {
            key: MessageKey::BriefLandingRevertedBranch,
            args: BTreeMap::from([("ref".into(), Scalar::Str("{ref}".into()))]),
            text_args: BTreeMap::new(),
        };
        for locale in Locale::ALL {
            let parts = message(locale, &msg).unwrap();
            let values: Vec<_> = parts
                .iter()
                .filter(|part| !matches!(part, Part::Literal(_)))
                .collect();
            assert_eq!(values, [&Part::Value(&msg.args["ref"])], "{locale:?}");
            for part in &parts {
                if let Part::Literal(text) = part {
                    assert!(!text.contains(['{', '}']), "{locale:?} {text}");
                }
            }
        }
    }

    #[test]
    fn the_empty_report_is_static_and_uses_the_requested_language() {
        for (locale, expected) in [
            (Locale::Ko, "보고서가 없습니다"),
            (Locale::En, "No diagnostic report"),
        ] {
            let notice = doctor_no_report(locale);
            assert!(notice.contains(expected), "{locale:?}: {notice}");
            assert!(notice.contains("orch doctor"));
            assert!(!notice.contains(['{', '}']));
        }
    }

    #[test]
    fn every_key_resolves_with_the_contract_argument_types() {
        for key in MessageKey::ALL {
            let mut msg = MessageRef {
                key,
                args: key
                    .args()
                    .iter()
                    .map(|&name| (name.into(), Scalar::Int(1)))
                    .collect(),
                text_args: key
                    .text_args()
                    .iter()
                    .map(|&name| (name.into(), DisplayText::new(name, TextOrigin::Model)))
                    .collect(),
            };
            for locale in Locale::ALL {
                let parts = message(locale, &msg).unwrap();
                assert!(!parts.is_empty(), "{locale:?} {key:?}");
                if msg.text_args.is_empty() {
                    let plain = PlainMessageRef {
                        key,
                        args: msg.args.clone(),
                    };
                    assert_eq!(label(locale, &plain).unwrap(), parts);
                }
            }
            msg.text_args.insert(
                "unexpected".into(),
                DisplayText::new("extra", TextOrigin::Worker),
            );
            assert!(message(Locale::En, &msg).is_none());
            msg.text_args.remove("unexpected");
            msg.args.insert("unexpected".into(), Scalar::Null);
            assert!(message(Locale::En, &msg).is_none());
        }
    }

    #[test]
    fn a_translation_can_omit_facts_but_cannot_print_enum_codes_or_expressions() {
        let route = MessageKey::DiagnosisRouteOption;
        assert!(route.args().contains(&"vendor"));
        assert_eq!(placeholders(route, "{vendor}"), None);
        assert_eq!(
            placeholders(route, "{offering_id}"),
            Some(BTreeSet::from(["offering_id"]))
        );
        let key = MessageKey::TodoPackageRequestTitle;
        assert_eq!(
            placeholders(key, "{package}"),
            Some(BTreeSet::from(["package"]))
        );
        for invalid in [
            "{name}",
            "{version_spec}",
            "{unknown}",
            "{name.foo}",
            "{name[0]}",
            "{name:>4}",
            "{name",
            "name}",
            "{}",
            "{{name}}",
            "{name}}",
        ] {
            assert_eq!(placeholders(key, invalid), None, "{invalid}");
        }
    }

    #[test]
    fn field_names_remain_tainted_and_are_never_reinterpreted() {
        let mut msg = MessageRef {
            key: MessageKey::OneWayDataFormatWhy,
            args: BTreeMap::new(),
            text_args: BTreeMap::from([
                (
                    "field_from".into(),
                    DisplayText::new("{field_to}", TextOrigin::Worker),
                ),
                (
                    "field_to".into(),
                    DisplayText::new("new", TextOrigin::Human),
                ),
            ]),
        };
        for locale in Locale::ALL {
            let parts = message(locale, &msg).unwrap();
            assert!(parts.contains(&Part::Text(&msg.text_args["field_from"])));
            assert!(parts.contains(&Part::Text(&msg.text_args["field_to"])));
        }
        msg.text_args.remove("field_from");
        msg.args
            .insert("field_from".into(), Scalar::Str("wrong".into()));
        assert!(message(Locale::Ko, &msg).is_none());
        let plain = PlainMessageRef {
            key: msg.key,
            args: BTreeMap::new(),
        };
        assert!(label(Locale::En, &plain).is_none());
    }

    #[test]
    fn fallback_uses_english_then_the_key() {
        let english = catalog("first = \"one\"");
        let selected = catalog("first = \"하나\"");
        assert_eq!(lookup(&selected, &english, "first"), "하나");
        assert_eq!(lookup(&Catalog::new(), &english, "first"), "one");
        assert_eq!(lookup(&selected, &english, "missing"), "missing");
    }
}
