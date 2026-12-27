// Generated with the types (see src/*.rs headers): one value of every contract type with
// every optional field set and every list non-empty, so a round trip touches every field.
#![allow(dead_code, clippy::too_many_lines)]

use orch_contract::ids::Kind;
use orch_contract::*;
use std::collections::BTreeMap;

pub fn message_ref() -> MessageRef {
    MessageRef {
        key: MessageKey::ALL[0],
        args: BTreeMap::from([("s".to_owned(), Scalar::Int(1))]),
        text_args: BTreeMap::from([("s".to_owned(), DisplayText::new("t", TextOrigin::Model))]),
    }
}

pub fn plain_message_ref() -> PlainMessageRef {
    PlainMessageRef {
        key: MessageKey::ALL[0],
        args: BTreeMap::from([("s".to_owned(), Scalar::Int(1))]),
    }
}

pub fn one_way_flag() -> OneWayFlag {
    OneWayFlag {
        kind: OneWayKind::ALL[0],
        paths: vec!["s".to_owned()],
        why: message_ref(),
        undo: message_ref(),
        judge_note: Some(DisplayText::new("t", TextOrigin::Model)),
        approval: Some(confirm_info()),
        paths_left_out: Some(1),
    }
}

pub fn modes() -> Modes {
    Modes {
        run_mode: RunMode::ALL[0],
        judge_diversity: JudgeDiversity::ALL[0],
        approval_default: ApprovalMode::ALL[0],
        locale: Locale::ALL[0],
        onboarding_tier: 1,
        human_reserve_pct: 1,
    }
}

pub fn stop_state() -> StopState {
    StopState {
        scope: "s".to_owned(),
        targets: vec!["s".to_owned()],
        since: 1.5,
    }
}

pub fn engine_health() -> EngineHealth {
    EngineHealth {
        state: EngineState::ALL[0],
        run_id: "s".to_owned(),
        started_at: Some(1.5),
        heartbeat_age_s: Some(1.5),
        lease: LeaseState::ALL[0],
        stops: vec![stop_state()],
        paused_reason: Some("s".to_owned()),
    }
}

pub fn counters() -> Counters {
    Counters {
        merged_today: 1,
        running: 1,
        judging: 1,
        merge_queue: 1,
        held: 1,
        waiting_human: 1,
    }
}

pub fn limit_observation() -> LimitObservation {
    LimitObservation {
        account: "s".to_owned(),
        window: "s".to_owned(),
        used_frac: 1.5,
        resets_at: Some(1.5),
        observed_at: 1.5,
        source: QuotaSource::ALL[0],
    }
}

pub fn limit_row() -> LimitRow {
    LimitRow {
        account: "s".to_owned(),
        vendor: "s".to_owned(),
        used_pct: Some(1.5),
        window: Some("s".to_owned()),
        resets_at: Some(1.5),
        source: QuotaSource::ALL[0],
        knowledge: QuotaKnowledge::ALL[0],
        observed_at: Some(1.5),
        concurrency_cap: Some(1),
    }
}

pub fn milestone_row() -> MilestoneRow {
    MilestoneRow {
        milestone: Milestone::ALL[0],
        total: 1,
        merged: 1,
        running: 1,
        held: 1,
    }
}

pub fn goal_row() -> GoalRow {
    GoalRow {
        goal_id: "s".to_owned(),
        repo_id: "s".to_owned(),
        title: DisplayText::new("t", TextOrigin::Model),
        phase: GoalPhase::ALL[0],
        approval_mode: ApprovalMode::ALL[0],
        metric_scoring: Some(MetricScoring::ALL[0]),
        landing_target: LandingTarget::ALL[0],
        form: Some(ArtifactForm::ALL[0]),
        playbook: PlaybookKind::ALL[0],
        verify_share: verify_share(),
        milestones: vec![milestone_row()],
        cards_total: 1,
        cards_merged: 1,
        started_at: 1.5,
        updated_at: 1.5,
        interrupted: true,
        preview_ready: true,
        briefing_id: Some("s".to_owned()),
        eta: Some(eta_estimate()),
        stage: Some(message_ref()),
        single_judge: Some(confirm_info()),
        origin: Some(GoalOrigin::ALL[0]),
    }
}

pub fn activity_line() -> ActivityLine {
    ActivityLine {
        at: 1.5,
        verb: ActivityVerb::ALL[0],
        object: Some(DisplayText::new("t", TextOrigin::Model)),
        stage: Some(message_ref()),
        idle_s: 1,
        tool_calls: 1,
    }
}

pub fn hold_brief() -> HoldBrief {
    HoldBrief {
        hold_kind: HoldKind::CardProblem,
        strikes: 1,
        since: 1.5,
    }
}

pub fn card_row() -> CardRow {
    CardRow {
        card_id: "s".to_owned(),
        goal_id: "s".to_owned(),
        lineage_id: "s".to_owned(),
        lineage_name: DisplayText::new("t", TextOrigin::Model),
        title: DisplayText::new("t", TextOrigin::Model),
        kind: CardKind::Build,
        playbook: PlaybookKind::ALL[0],
        milestone: Some(Milestone::ALL[0]),
        state: CardState::Waiting,
        activity: Some(activity_line()),
        attempt_id: Some("s".to_owned()),
        attempt_mode: Some(AttemptMode::ALL[0]),
        arena_peer: Some("s".to_owned()),
        one_way: vec![OneWayKind::ALL[0]],
        route: Some("s".to_owned()),
        model: Some(model_info()),
        place: Some("s".to_owned()),
        elapsed_s: Some(1),
        hold: Some(hold_brief()),
        hold_reason: Some(DisplayText::new("t", TextOrigin::Worker)),
        retry_at: Some(1.5),
        stall: Some(stall_reason()),
        eta: Some(eta_estimate()),
        size_raised: Some(size_raise()),
        cause_ask: Some(CauseAskState::ALL[0]),
    }
}

pub fn size_raise() -> SizeRaise {
    SizeRaise {
        from: CardSize::ALL[0],
        to: CardSize::ALL[1],
        reasons: vec![message_ref()],
    }
}

pub fn stall_reason() -> StallReason {
    StallReason {
        class: StallClass::Order,
        reason: StallCode::Dependency,
        blocked_by: Some("s".to_owned()),
    }
}

pub fn stalled_card() -> StalledCard {
    StalledCard {
        goal_id: "s".to_owned(),
        card_id: "s".to_owned(),
        stall: stall_reason(),
        retry_at: Some(1.5),
    }
}

pub fn place_row() -> PlaceRow {
    PlaceRow {
        place: "s".to_owned(),
        kind: "s".to_owned(),
        free_gib: Some(1.5),
        pressure: Some("s".to_owned()),
        blocked_reason: Some(message_ref()),
        free_disk_gib: Some(1.5),
    }
}

pub fn model_info() -> ModelInfo {
    ModelInfo {
        harness: "s".to_owned(),
        cli_version: Some("s".to_owned()),
        vendor: "s".to_owned(),
        alias: Some("s".to_owned()),
        requested: Some("s".to_owned()),
        reported: Some("s".to_owned()),
        served: vec!["s".to_owned()],
        confidence: ModelConfidence::ALL[0],
        effort: Some("s".to_owned()),
        mismatch: true,
    }
}

pub fn route_skip() -> RouteSkip {
    RouteSkip {
        offering_id: "s".to_owned(),
        reason: message_ref(),
    }
}

pub fn role_route_view() -> RoleRouteView {
    RoleRouteView {
        role: "s".to_owned(),
        order: vec!["s".to_owned()],
        active: vec!["s".to_owned()],
        models: vec![model_info()],
        skipped: vec![route_skip()],
        running_attempts: 1,
    }
}

pub fn commander_view() -> CommanderView {
    CommanderView {
        state: CommanderState::ALL[0],
        generation: Some(1),
        route: Some("s".to_owned()),
        model: Some(model_info()),
        context_pct: Some(1.5),
        last_turn_at: Some(1.5),
        actions_pending: 1,
    }
}

pub fn model_count() -> ModelCount {
    ModelCount {
        label: "s".to_owned(),
        vendor: "s".to_owned(),
        running: 1,
    }
}

pub fn verify_share() -> VerifyShare {
    VerifyShare {
        target: 1.5,
        actual: Some(1.5),
    }
}

pub fn orchestration_view() -> OrchestrationView {
    OrchestrationView {
        engine_version: "s".to_owned(),
        run_mode: RunMode::ALL[0],
        commander: commander_view(),
        roles: vec![role_route_view()],
        workers_by_model: vec![model_count()],
        verify_share: verify_share(),
        effective_width: Some(1.5),
    }
}

pub fn recovery_banner() -> RecoveryBanner {
    RecoveryBanner {
        goal_ids: vec!["s".to_owned()],
        cards_left: 1,
        cause: "s".to_owned(),
    }
}

pub fn banner() -> Banner {
    Banner {
        banner_id: "s".to_owned(),
        kind: "s".to_owned(),
        message: message_ref(),
        // Later than every test event: an expired banner leaves the snapshot (DESIGN.md §27.6).
        expires_at: Some(1.0e10),
    }
}

pub fn snapshot() -> Snapshot {
    Snapshot {
        contract_version: "s".to_owned(),
        run_id: "s".to_owned(),
        seq: 1,
        at: 1.5,
        modes: modes(),
        engine: engine_health(),
        orchestration: orchestration_view(),
        counters: counters(),
        limits: vec![limit_row()],
        places: vec![place_row()],
        goals: vec![goal_row()],
        cards: vec![card_row()],
        todo: todo_board(),
        phase0: vec![phase0_session()],
        recovery: Some(recovery_banner()),
        banners: vec![banner()],
        unread_briefings: 1,
    }
}

pub fn choice_option() -> ChoiceOption {
    ChoiceOption {
        value: "s".to_owned(),
        label: plain_message_ref(),
    }
}

pub fn param_spec() -> ParamSpec {
    ParamSpec {
        name: "s".to_owned(),
        r#type: "s".to_owned(),
        required: true,
        max_len: Some(1),
        choices: vec![choice_option()],
    }
}

pub fn action_spec() -> ActionSpec {
    ActionSpec {
        action: Some(ActionKind::ALL[0]),
        query: None,
        copy: None,
        key: "s".to_owned(),
        label: plain_message_ref(),
        human_only: true,
        needs_confirm: true,
        destructive: true,
        params: vec![param_spec()],
    }
}

/// `ActionSpec` is exactly one of action, query and copy, so one sample cannot fill all three:
/// the other two targets get their own sample.
pub fn action_spec_query() -> ActionSpec {
    ActionSpec {
        action: None,
        query: Some("s".to_owned()),
        ..action_spec()
    }
}

pub fn action_spec_copy() -> ActionSpec {
    ActionSpec {
        action: None,
        copy: Some(command_spec()),
        ..action_spec()
    }
}

pub fn premise_report() -> PremiseReport {
    PremiseReport {
        card_id: "s".to_owned(),
        attempt_id: "s".to_owned(),
        premise: DisplayText::new("t", TextOrigin::Model),
        evidence: DisplayText::new("t", TextOrigin::Model),
        proposal: DisplayText::new("t", TextOrigin::Model),
        reviewer: Some(model_info()),
        replan: Some(plan_preview()),
        weakens_acceptance: true,
    }
}

pub fn todo_item() -> TodoItem {
    TodoItem {
        item_id: "s".to_owned(),
        version: 1,
        kind: TodoKind::ALL[0],
        urgency: Urgency::ALL[0],
        level: Level::Info,
        target: Some(TargetRef::new(Kind::Card, "C00001").unwrap()),
        title: message_ref(),
        detail: Some(DisplayText::new("t", TextOrigin::Model)),
        created_at: 1.5,
        actions: vec![action_spec()],
        premise_report: Some(premise_report()),
        one_way: vec![one_way_flag()],
        package: Some(package_request()),
        proof: Some(proof_failed_ref()),
        control_apply: Some(control_apply_ref()),
        covers: Some(vec!["s".to_owned()]),
        repo_changes: Some(vec![message_ref()]),
        route_off: Some(route_skip()),
        violations: Some(vec![violation()]),
    }
}

pub fn control_apply_ref() -> ControlApplyRef {
    ControlApplyRef {
        plan_hash: "s".to_owned(),
    }
}

pub fn proof_failed_ref() -> ProofFailedRef {
    ProofFailedRef {
        bundle_id: "s".to_owned(),
        milestone: Milestone::ALL[0],
    }
}

pub fn todo_board() -> TodoBoard {
    TodoBoard {
        decide_now: vec![todo_item()],
        fyi: vec![todo_item()],
    }
}

pub fn goal_status() -> GoalStatus {
    GoalStatus {
        goal_id: "s".to_owned(),
        phase: GoalPhase::ALL[0],
        playbook: PlaybookKind::ALL[0],
        cards_total: 1,
        cards_merged: 1,
        held: 1,
    }
}

pub fn todo_brief() -> TodoBrief {
    TodoBrief {
        item_id: "s".to_owned(),
        kind: TodoKind::ALL[0],
        urgency: Urgency::ALL[0],
        target: Some(TargetRef::new(Kind::Card, "C00001").unwrap()),
    }
}

pub fn status_json() -> StatusJson {
    StatusJson {
        contract_version: "s".to_owned(),
        at: 1.5,
        engine: engine_health(),
        modes: modes(),
        counters: counters(),
        limits: vec![limit_row()],
        goals: vec![goal_status()],
        todo: vec![todo_brief()],
        stalled: Some(vec![stalled_card()]),
    }
}

pub fn action_request() -> ActionRequest {
    ActionRequest {
        request_id: "s".to_owned(),
        action: ActionKind::ALL[0],
        item_id: Some("s".to_owned()),
        target: Some(TargetRef::new(Kind::Card, "C00001").unwrap()),
        params: action_params(),
        expect: expect(),
    }
}

pub fn blueprint_ref() -> BlueprintRef {
    BlueprintRef {
        goal_id: "s".to_owned(),
        version: 1,
        hash: "s".to_owned(),
    }
}

pub fn expect() -> Expect {
    Expect {
        snapshot_seq: Some(1),
        item_version: Some(1),
        blueprint: Some(blueprint_ref()),
        merge_id: Some("s".to_owned()),
    }
}

pub fn receipt() -> Receipt {
    Receipt {
        receipt_id: "s".to_owned(),
        message: message_ref(),
    }
}

pub fn action_error() -> ActionError {
    ActionError {
        code: "s".to_owned(),
        message: message_ref(),
    }
}

pub fn confirm_challenge() -> ConfirmChallenge {
    ConfirmChallenge {
        challenge_id: "s".to_owned(),
        op: ActionKind::ALL[0],
        op_label: message_ref(),
        human_only: true,
        expires_at: 1.5,
    }
}

pub fn action_response() -> ActionResponse {
    ActionResponse {
        request_id: "s".to_owned(),
        status: ActionStatus::ALL[0],
        receipt: Some(receipt()),
        error: Some(action_error()),
        challenge: Some(confirm_challenge()),
        effects: vec![TargetRef::new(Kind::Card, "C00001").unwrap()],
        result: Some(action_result()),
    }
}

pub fn question_option() -> QuestionOption {
    QuestionOption {
        n: 1,
        text: DisplayText::new("t", TextOrigin::Model),
        recommended: true,
    }
}

pub fn answer() -> Answer {
    Answer {
        choice: AnswerChoice::ALL[0],
        free_text: Some(DisplayText::new("t", TextOrigin::Model)),
    }
}

pub fn question() -> Question {
    Question {
        question_id: "s".to_owned(),
        topic: QuestionTopic::ALL[0],
        prompt: DisplayText::new("t", TextOrigin::Model),
        options: vec![question_option()],
        answer: Some(answer()),
    }
}

pub fn folder_info() -> FolderInfo {
    FolderInfo {
        path_display: "s".to_owned(),
        kind: FolderKind::ALL[0],
        default_branch: Some("s".to_owned()),
        dirty_files: Some(1),
        manifests: vec!["s".to_owned()],
        languages: vec!["s".to_owned()],
    }
}

pub fn attachment_ref() -> AttachmentRef {
    AttachmentRef {
        name: "s".to_owned(),
        bytes: 1,
        sha256: "s".to_owned(),
    }
}

pub fn free_section() -> FreeSection {
    FreeSection {
        title: DisplayText::new("t", TextOrigin::Model),
        body: DisplayText::new("t", TextOrigin::Model),
    }
}

pub fn free_design() -> FreeDesign {
    FreeDesign {
        headline: DisplayText::new("t", TextOrigin::Model),
        sections: vec![free_section()],
    }
}

pub fn skeleton_entry() -> SkeletonEntry {
    SkeletonEntry {
        path: "s".to_owned(),
        kind: SkeletonKind::ALL[0],
        purpose: DisplayText::new("t", TextOrigin::Model),
        layer: Some("s".to_owned()),
    }
}

pub fn landing_plan() -> LandingPlan {
    LandingPlan {
        target: LandingTarget::ALL[0],
        branch: "s".to_owned(),
        remote: Some("s".to_owned()),
        auto_apply: true,
        available: vec![LandingTarget::ALL[0]],
        remote_public: Some(true),
    }
}

pub fn limit_plan() -> LimitPlan {
    LimitPlan {
        preset: LimitPreset::ALL[0],
        human_reserve_pct: 1,
        allow_api_fallback: true,
        time_box_min: Some(1),
    }
}

pub fn work_zone() -> WorkZone {
    WorkZone {
        zone_id: "s".to_owned(),
        name: DisplayText::new("t", TextOrigin::Model),
        owns_paths: vec!["s".to_owned()],
    }
}

pub fn hillclimb_stop() -> HillclimbStop {
    HillclimbStop {
        metric_check: "s".to_owned(),
        target: Some(1.5),
        min_experiments: 1,
        max_experiments: Some(1),
    }
}

pub fn milestone_plan() -> MilestonePlan {
    MilestonePlan {
        milestone: Milestone::ALL[0],
        role: MilestoneRole::ALL[0],
        goal: DisplayText::new("t", TextOrigin::Model),
        done_when: vec!["s".to_owned()],
        proofs: vec!["s".to_owned()],
        hillclimb: Some(hillclimb_stop()),
    }
}

pub fn work_plan() -> WorkPlan {
    WorkPlan {
        zones: vec![work_zone()],
        milestones: vec![milestone_plan()],
        landing: landing_plan(),
        limits: limit_plan(),
    }
}

pub fn common_contracts() -> CommonContracts {
    CommonContracts {
        verification: verification_spec(),
        environment: env_config(),
        work: work_plan(),
    }
}

pub fn arena_spec() -> ArenaSpec {
    ArenaSpec {
        question: DisplayText::new("t", TextOrigin::Model),
        options: (
            DisplayText::new("t", TextOrigin::Model),
            DisplayText::new("t", TextOrigin::Model),
        ),
        criteria: vec![DisplayText::new("t", TextOrigin::Model)],
    }
}

pub fn guardrail_spec() -> GuardrailSpec {
    GuardrailSpec {
        rule_id: "s".to_owned(),
        kind: GuardrailKind::ALL[0],
        tool: "s".to_owned(),
        enabled: true,
        origin: "s".to_owned(),
        config_paths: vec!["s".to_owned()],
        warn_until: Some(Milestone::ALL[0]),
    }
}

pub fn state_edge() -> StateEdge {
    StateEdge {
        src: "s".to_owned(),
        dst: "s".to_owned(),
        required: true,
    }
}

pub fn violation() -> Violation {
    Violation {
        field_path: "s".to_owned(),
        code: "s".to_owned(),
        message: message_ref(),
        reason: Some(DisplayText::new("t", TextOrigin::Model)),
    }
}

pub fn confirm_info() -> ConfirmInfo {
    ConfirmInfo {
        at: 1.5,
        by: "s".to_owned(),
    }
}

pub fn requirement() -> Requirement {
    Requirement {
        id: "s".to_owned(),
        when: Some(DisplayText::new("t", TextOrigin::Model)),
        expect: DisplayText::new("t", TextOrigin::Model),
    }
}

pub fn blueprint() -> Blueprint {
    Blueprint {
        goal_id: "s".to_owned(),
        version: 1,
        hash: "s".to_owned(),
        form: ArtifactForm::ALL[0],
        form_label: Some(DisplayText::new("t", TextOrigin::Model)),
        summary: free_design(),
        contracts: common_contracts(),
        skeleton: vec![skeleton_entry()],
        approval_mode: ApprovalMode::ALL[0],
        playbook: PlaybookKind::ALL[0],
        playbook_reason: message_ref(),
        playbook_auto: true,
        arena: Some(arena_spec()),
        guardrails: vec![guardrail_spec()],
        layers: vec!["s".to_owned()],
        states: vec!["s".to_owned()],
        transitions: vec![state_edge()],
        origin: TextOrigin::Engine,
        made_by: Some(model_info()),
        created_at: 1.5,
        confirmed: Some(confirm_info()),
        violations: vec![violation()],
        field_origins: [("s".to_owned(), FieldOrigin::ALL[0])]
            .into_iter()
            .collect(),
        eta: eta_estimate(),
        applied_skills: vec!["s".to_owned()],
        requirements: Some(vec![requirement()]),
        follows_goal: Some("s".to_owned()),
        one_way: Some(vec![one_way_flag()]),
    }
}

pub fn suite_left_out() -> SuiteLeftOut {
    SuiteLeftOut {
        check_id: "s".to_owned(),
        runner: "s".to_owned(),
        cwd: "s".to_owned(),
        reason: LeftOutReason::ALL[0],
        detail: Some(message_ref()),
        checked_at: 1.5,
    }
}

pub fn prepare_progress() -> PrepareProgress {
    PrepareProgress {
        steps: vec![(PrepareStep::ALL[0], StepStatus::ALL[0])],
        failed_detail: Some(message_ref()),
        log_tail: vec![DisplayText::new("t", TextOrigin::Model)],
        skipped_detail: Some(message_ref()),
        suites_left_out: Some(vec![suite_left_out()]),
    }
}

pub fn failure_menu() -> FailureMenu {
    FailureMenu {
        menu: "s".to_owned(),
        actions: vec![action_spec()],
    }
}

pub fn plan_card() -> PlanCard {
    PlanCard {
        card_id: Some("s".to_owned()),
        slug: "s".to_owned(),
        title: DisplayText::new("t", TextOrigin::Model),
        kind: CardKind::Build,
        milestone: Milestone::ALL[0],
        zone_id: Some("s".to_owned()),
        depends_on: vec!["s".to_owned()],
        playbook: PlaybookKind::ALL[0],
        arena: true,
        requirement_ids: Some(vec!["s".to_owned()]),
        difficulty: Some(Difficulty::ALL[0]),
        route: Some("s".to_owned()),
        model: Some(model_info()),
        skills: Some(vec!["s".to_owned()]),
        notes: Some(vec![message_ref()]),
    }
}

pub fn plan_preview() -> PlanPreview {
    PlanPreview {
        cards: vec![plan_card()],
        review_rounds: 1,
        violations: vec![violation()],
        m1_eta: eta_estimate(),
        total_eta: eta_estimate(),
        limit_safety: LimitSafety::ALL[0],
        one_way: Some(vec![one_way_flag()]),
    }
}

pub fn playbook_guess() -> PlaybookGuess {
    PlaybookGuess {
        playbook: PlaybookKind::ALL[0],
        reason: message_ref(),
    }
}

pub fn planning_wait() -> PlanningWait {
    PlanningWait {
        skipped: vec![route_skip()],
        retry_at: Some(1.5),
    }
}

pub fn stage_run() -> StageRun {
    StageRun {
        started_at: 1.5,
        eta: Some(eta_estimate()),
    }
}

pub fn phase0_session() -> Phase0Session {
    Phase0Session {
        goal_id: "s".to_owned(),
        phase: GoalPhase::ALL[0],
        input_text: DisplayText::new("t", TextOrigin::Model),
        attachments: vec![attachment_ref()],
        folder: folder_info(),
        approval_mode: ApprovalMode::ALL[0],
        questions: vec![question()],
        blueprint: Some(blueprint()),
        prepare: Some(prepare_progress()),
        plan: Some(plan_preview()),
        countdown_deadline: Some(1.5),
        failure: Some(failure_menu()),
        playbook_guess: Some(playbook_guess()),
        waiting: Some(planning_wait()),
        running: Some(stage_run()),
    }
}

pub fn env_var() -> EnvVar {
    EnvVar {
        name: "s".to_owned(),
        value: "s".to_owned(),
    }
}

pub fn command_spec() -> CommandSpec {
    CommandSpec {
        argv: vec!["s".to_owned()],
        cwd: "s".to_owned(),
        env: vec![env_var()],
        timeout_s: 1,
        display: "s".to_owned(),
    }
}

pub fn j_unit_check() -> JUnitCheck {
    JUnitCheck {
        check_id: "s".to_owned(),
        runner: "s".to_owned(),
        argv: vec!["s".to_owned()],
        expect: junit_expect(),
        scope: CheckScope::ALL[0],
        cwd: TOP_FOLDER.to_owned(),
    }
}

pub fn http_probe() -> HttpProbe {
    HttpProbe {
        method: "s".to_owned(),
        path: "s".to_owned(),
        expect_status: 1,
        body_contains: Some("s".to_owned()),
        json_keys: vec!["s".to_owned()],
    }
}

pub fn smoke_http_check() -> SmokeHttpCheck {
    SmokeHttpCheck {
        check_id: "s".to_owned(),
        start: command_spec(),
        ready_path: "s".to_owned(),
        ready_timeout_s: 1,
        probes: vec![http_probe()],
    }
}

pub fn smoke_cli_check() -> SmokeCliCheck {
    SmokeCliCheck {
        check_id: "s".to_owned(),
        command: command_spec(),
        stdin: Some("s".to_owned()),
        expect_exit: 1,
        stdout_contains: vec!["s".to_owned()],
        stdout_json_keys: vec!["s".to_owned()],
    }
}

pub fn scorer_ref() -> ScorerRef {
    ScorerRef {
        scorer_id: "s".to_owned(),
        sha256: "s".to_owned(),
    }
}

pub fn dataset_ref() -> DatasetRef {
    DatasetRef {
        dataset_id: "s".to_owned(),
        sha256: "s".to_owned(),
    }
}

pub fn improvement() -> Improvement {
    Improvement {
        mode: "s".to_owned(),
        k: 1.5,
    }
}

pub fn fold_plan() -> FoldPlan {
    FoldPlan {
        select: vec![1],
        confirm: vec![1],
    }
}

pub fn metric_check() -> MetricCheck {
    MetricCheck {
        check_id: "s".to_owned(),
        predict: command_spec(),
        scorer: scorer_ref(),
        holdout: dataset_ref(),
        metric_name: "s".to_owned(),
        direction: "s".to_owned(),
        baseline: Some(1.5),
        improvement: improvement(),
        seeds: 1,
        folds: fold_plan(),
    }
}

pub fn artifact_check() -> ArtifactCheck {
    ArtifactCheck {
        check_id: "s".to_owned(),
        produce: Some(command_spec()),
        path_glob: "s".to_owned(),
        format: "s".to_owned(),
        columns: vec!["s".to_owned()],
        rows_min: Some(1),
        size_max_mb: 1,
    }
}

pub fn guardrail_check() -> GuardrailCheck {
    GuardrailCheck {
        check_id: "s".to_owned(),
        guardrail_kind: GuardrailKind::ALL[0],
        tool: "s".to_owned(),
        command: command_spec(),
        rules: vec!["s".to_owned()],
        warn_until: Some(Milestone::ALL[0]),
    }
}

pub fn check_all() -> Vec<Check> {
    vec![
        Check::JUnitCheck(j_unit_check()),
        Check::SmokeHttpCheck(smoke_http_check()),
        Check::SmokeCliCheck(smoke_cli_check()),
        Check::MetricCheck(metric_check()),
        Check::ArtifactCheck(artifact_check()),
        Check::GuardrailCheck(guardrail_check()),
    ]
}

pub fn check() -> Check {
    check_all().remove(0)
}

pub fn ratchet_count() -> RatchetCount {
    RatchetCount {
        rule_id: "s".to_owned(),
        path: "s".to_owned(),
        count: 1,
    }
}

pub fn ratchet_baseline() -> RatchetBaseline {
    RatchetBaseline {
        counts: vec![ratchet_count()],
        updated_at: 1.5,
    }
}

pub fn ui_step() -> UiStep {
    UiStep {
        op: "s".to_owned(),
        selector: Some("s".to_owned()),
        value: Some("s".to_owned()),
    }
}

pub fn dom_expect() -> DomExpect {
    DomExpect {
        selector: "s".to_owned(),
        text_contains: Some("s".to_owned()),
        role: Some("s".to_owned()),
        count_min: Some(1),
    }
}

pub fn submission_limits() -> SubmissionLimits {
    SubmissionLimits {
        runtime_s: Some(1),
        memory_mib: Some(1),
        file_mb: Some(1),
        format: Some("s".to_owned()),
        per_day: Some(1),
    }
}

pub fn proof_expect() -> ProofExpect {
    ProofExpect {
        http: vec![http_probe()],
        dom: vec![dom_expect()],
        exit_code: Some(1),
        stdout_contains: vec!["s".to_owned()],
        metric_check: Some("s".to_owned()),
        limits: Some(submission_limits()),
    }
}

pub fn proof_step() -> ProofStep {
    ProofStep {
        proof_id: "s".to_owned(),
        kind: ProofKind::ALL[0],
        path: ProofPath::ALL[0],
        area: Some("s".to_owned()),
        command: Some(command_spec()),
        route: Some("s".to_owned()),
        ui: vec![ui_step()],
        stdin: Some("s".to_owned()),
        transitions: vec!["s".to_owned()],
        expect: proof_expect(),
        required: true,
    }
}

pub fn feature_area() -> FeatureArea {
    FeatureArea {
        area: "s".to_owned(),
        paths: vec!["s".to_owned()],
    }
}

pub fn feature_map_checks() -> FeatureMapChecks {
    FeatureMapChecks {
        areas: vec![feature_area()],
        format_blocking: true,
        stale_to_judge: true,
        max_bytes: 1,
    }
}

pub fn verification_spec() -> VerificationSpec {
    VerificationSpec {
        spec_version: 1,
        checks: vec![check()],
        seed_check: "s".to_owned(),
        full_test: vec!["s".to_owned()],
        m1_checks: vec!["s".to_owned()],
        network: NetworkNeed::ALL[0],
        gpu: GpuNeed::ALL[0],
        metric_scoring: MetricScoring::ALL[0],
        proofs: vec![proof_step()],
        red_on_base: BTreeMap::from([(MilestoneRole::ALL[0], BasePolarity::ALL[0])]),
        feature_map_checks: feature_map_checks(),
        ratchet: Some(ratchet_baseline()),
        hash: "s".to_owned(),
    }
}

pub fn toolchain() -> Toolchain {
    Toolchain {
        lang: "s".to_owned(),
        version: Some("s".to_owned()),
        manager: "s".to_owned(),
    }
}

pub fn package_spec() -> PackageSpec {
    PackageSpec {
        ecosystem: Ecosystem::ALL[0],
        name: "s".to_owned(),
        version_spec: Some("s".to_owned()),
        source: "s".to_owned(),
        approved_by: "s".to_owned(),
        request_id: Some("s".to_owned()),
        cwd: TOP_FOLDER.to_owned(),
    }
}

pub fn package_request() -> PackageRequest {
    PackageRequest {
        request_id: "s".to_owned(),
        goal_id: "s".to_owned(),
        card_id: "s".to_owned(),
        attempt_id: "s".to_owned(),
        ecosystem: Ecosystem::ALL[0],
        name: "s".to_owned(),
        version_spec: Some("s".to_owned()),
        change: PackageChange::ALL[0],
        reason: DisplayText::new("t", TextOrigin::Model),
        state: "s".to_owned(),
        decided_by: Some("s".to_owned()),
    }
}

pub fn local_env() -> LocalEnv {
    LocalEnv {
        kind: "s".to_owned(),
        path: "s".to_owned(),
        cache_key: "s".to_owned(),
    }
}

pub fn docker_env() -> DockerEnv {
    DockerEnv {
        base_image: "s".to_owned(),
        dockerfile_sha256: "s".to_owned(),
        image_tag: "s".to_owned(),
        build: "s".to_owned(),
    }
}

pub fn env_policy() -> EnvPolicy {
    EnvPolicy {
        allow: vec!["s".to_owned()],
        deny_patterns: vec!["s".to_owned()],
        passthrough: vec!["s".to_owned()],
    }
}

pub fn network_policy() -> NetworkPolicy {
    NetworkPolicy {
        install_registries: vec!["s".to_owned()],
        checks: NetworkNeed::ALL[0],
    }
}

pub fn gpu_policy() -> GpuPolicy {
    GpuPolicy {
        mps: true,
        cuda: true,
    }
}

pub fn mock_boundary() -> MockBoundary {
    MockBoundary {
        name: "s".to_owned(),
        base_url_env: "s".to_owned(),
        fixture_dir: "s".to_owned(),
    }
}

pub fn env_config() -> EnvConfig {
    EnvConfig {
        env_id: "s".to_owned(),
        toolchains: vec![toolchain()],
        packages: vec![package_spec()],
        local_env: Some(local_env()),
        metric_docker: Some(docker_env()),
        env_policy: env_policy(),
        network: network_policy(),
        gpu: gpu_policy(),
        external_api_mocks: vec![mock_boundary()],
        lockfiles: vec!["s".to_owned()],
        hash: "s".to_owned(),
    }
}

pub fn remote_info() -> RemoteInfo {
    RemoteInfo {
        name: "s".to_owned(),
        host: "s".to_owned(),
        visibility: "s".to_owned(),
        url_display: "s".to_owned(),
    }
}

pub fn guardrail_tool() -> GuardrailTool {
    GuardrailTool {
        kind: GuardrailKind::ALL[0],
        tool: "s".to_owned(),
        config: "s".to_owned(),
        strict: Some(true),
    }
}

pub fn repo_profile() -> RepoProfile {
    RepoProfile {
        repo_id: "s".to_owned(),
        profile_version: 1,
        source_display: "s".to_owned(),
        source_kind: "s".to_owned(),
        default_branch: "s".to_owned(),
        integration_branch: "s".to_owned(),
        remote: Some(remote_info()),
        form: ArtifactForm::ALL[0],
        languages: vec!["s".to_owned()],
        manifests: vec!["s".to_owned()],
        verification: verification_spec(),
        env: env_config(),
        guardrail_tools: vec![guardrail_tool()],
        guardrail_gaps: vec!["s".to_owned()],
        protected_extra: vec!["s".to_owned()],
        landing_default: LandingTarget::ALL[0],
        hash: "s".to_owned(),
        confirmed_at: 1.5,
    }
}

pub fn cli_detect() -> CliDetect {
    CliDetect {
        harness: "s".to_owned(),
        path_display: Some("s".to_owned()),
        version: Some("s".to_owned()),
        tested: true,
        adapter: "s".to_owned(),
        login: LoginState::ALL[0],
        credential: "s".to_owned(),
        model_tiers: Some(1),
        quota_source: QuotaSource::ALL[0],
        catalog_source: "s".to_owned(),
    }
}

pub fn docker_detect() -> DockerDetect {
    DockerDetect {
        installed: true,
        running: true,
        version: Some("s".to_owned()),
        memory_gib: Some(1.5),
    }
}

pub fn platform_info() -> PlatformInfo {
    PlatformInfo {
        os: "s".to_owned(),
        arch: "s".to_owned(),
        apple_silicon: true,
        gpu: "s".to_owned(),
        secrets_backend: SecretsBackend::ALL[0],
        daemon_backend: "s".to_owned(),
    }
}

pub fn terminal_info() -> TerminalInfo {
    TerminalInfo {
        program: Some("s".to_owned()),
        truecolor: true,
        clipboard: "s".to_owned(),
        select_bypass: MessageKey::ALL[0],
    }
}

pub fn blocker() -> Blocker {
    Blocker {
        code: "s".to_owned(),
        message: message_ref(),
        fix: message_ref(),
    }
}

pub fn route_proposal() -> RouteProposal {
    RouteProposal {
        role: "s".to_owned(),
        offering_ids: vec!["s".to_owned()],
    }
}

pub fn onboard_proposal() -> OnboardProposal {
    OnboardProposal {
        routes: vec![route_proposal()],
        judge_diversity: JudgeDiversity::ALL[0],
        run_mode: RunMode::ALL[0],
        approval: ApprovalMode::ALL[0],
        human_reserve_pct: 1,
        allow_api_fallback: true,
        locale: Locale::ALL[0],
        warnings: vec![message_ref()],
    }
}

pub fn detect_report() -> DetectReport {
    DetectReport {
        at: 1.5,
        clis: vec![cli_detect()],
        docker: docker_detect(),
        git_ok: true,
        python_ok: true,
        platform: platform_info(),
        terminal: terminal_info(),
        folder: folder_info(),
        proposal: onboard_proposal(),
        blockers: vec![blocker()],
    }
}

pub fn doctor_finding() -> DoctorFinding {
    DoctorFinding {
        code: "s".to_owned(),
        level: Level::Warn,
        subject: Some("s".to_owned()),
        message: message_ref(),
        fix: Some(message_ref()),
    }
}

pub fn doctor_report() -> DoctorReport {
    DoctorReport {
        at: 1.5,
        clis: vec![cli_detect()],
        docker: docker_detect(),
        git_ok: true,
        limits: vec![limit_row()],
        skills: vec![personal_skill()],
        idle_rules: vec!["s".to_owned()],
        findings: vec![doctor_finding()],
    }
}

pub fn setting_option() -> SettingOption {
    SettingOption {
        value: Scalar::Int(1),
        label: message_ref(),
        security: "s".to_owned(),
        entry: Some("s".to_owned()),
    }
}

/// A map row (`parser.pins`): its value is in `map`, so the nested duplicate-key check sees it.
pub fn setting_row() -> SettingRow {
    SettingRow {
        key: SettingKey::ParserPins,
        scope: Some("s".to_owned()),
        value: Scalar::Null,
        options: vec![setting_option()],
        disabled_reason: Some(message_ref()),
        list: Vec::new(),
        map: BTreeMap::from([("s".to_owned(), "s".to_owned())]),
    }
}

/// A list row (`quota.save_order`): its value is in `list`.
pub fn setting_row_list() -> SettingRow {
    SettingRow {
        key: SettingKey::QuotaSaveOrder,
        scope: Some("s".to_owned()),
        value: Scalar::Null,
        options: vec![SettingOption {
            entry: None,
            ..setting_option()
        }],
        disabled_reason: Some(message_ref()),
        list: vec!["s".to_owned()],
        map: BTreeMap::new(),
    }
}

pub fn promote_step_state() -> PromoteStepState {
    PromoteStepState {
        step: PromoteStep::ALL[0],
        status: StepStatus::ALL[0],
        detail: Some(message_ref()),
    }
}

pub fn settings_view() -> SettingsView {
    SettingsView {
        rows: vec![setting_row()],
        clis: vec![cli_detect()],
        promote: vec![promote_step_state()],
    }
}

pub fn web_block() -> WebBlock {
    WebBlock {
        run: command_spec(),
        url: "s".to_owned(),
        smoke_ok: true,
    }
}

pub fn cli_block() -> CliBlock {
    CliBlock {
        run: command_spec(),
        example_stdin: Some("s".to_owned()),
        expect: Some("s".to_owned()),
    }
}

pub fn ml_block() -> MlBlock {
    MlBlock {
        metric_name: "s".to_owned(),
        baseline: Some(1.5),
        score_mean: 1.5,
        score_std: 1.5,
        seeds: 1,
        submission_path: Some("s".to_owned()),
        submission_ok: Some(true),
    }
}

pub fn library_block() -> LibraryBlock {
    LibraryBlock {
        install: Some(command_spec()),
        test: command_spec(),
    }
}

pub fn artifact_row() -> ArtifactRow {
    ArtifactRow {
        path: "s".to_owned(),
        bytes: 1,
        check_ok: Some(true),
    }
}

pub fn generic_block() -> GenericBlock {
    GenericBlock {
        artifacts: vec![artifact_row()],
    }
}

pub fn output_block_all() -> Vec<OutputBlock> {
    vec![
        OutputBlock::WebBlock(web_block()),
        OutputBlock::CliBlock(cli_block()),
        OutputBlock::MlBlock(ml_block()),
        OutputBlock::LibraryBlock(library_block()),
        OutputBlock::GenericBlock(generic_block()),
    ]
}

pub fn output_block() -> OutputBlock {
    output_block_all().remove(0)
}

pub fn metric_value() -> MetricValue {
    MetricValue {
        name: "s".to_owned(),
        value: 1.5,
        baseline: Some(1.5),
        noise_band: 1.5,
        fold: "s".to_owned(),
    }
}

pub fn proof_artifact() -> ProofArtifact {
    ProofArtifact {
        artifact_id: "s".to_owned(),
        proof_id: Some("s".to_owned()),
        kind: ProofKind::ALL[0],
        title: message_ref(),
        path: Some(ProofPath::ALL[0]),
        status: "s".to_owned(),
        required: true,
        flaky: true,
        sha: "s".to_owned(),
        how: message_ref(),
        command: Some(command_spec()),
        file: Some("s".to_owned()),
        excerpt: Some(DisplayText::new("t", TextOrigin::Model)),
        metric: Some(metric_value()),
    }
}

pub fn proof_bundle() -> ProofBundle {
    ProofBundle {
        bundle_id: "s".to_owned(),
        goal_id: "s".to_owned(),
        milestone: Milestone::ALL[0],
        card_id: Some("s".to_owned()),
        sha: "s".to_owned(),
        playbook: PlaybookKind::ALL[0],
        artifacts: vec![proof_artifact()],
        unexercised_transitions: vec!["s".to_owned()],
        created_at: 1.5,
    }
}

pub fn lesson_candidate() -> LessonCandidate {
    LessonCandidate {
        lesson_id: "s".to_owned(),
        source: "s".to_owned(),
        signature: "s".to_owned(),
        occurrences: 1,
        evidence: vec![TargetRef::new(Kind::Card, "C00001").unwrap()],
        guard_kind: GuardKind::ALL[0],
        summary: message_ref(),
        draft_card_ref: "s".to_owned(),
        state: "s".to_owned(),
    }
}

pub fn feature_map_ref() -> FeatureMapRef {
    FeatureMapRef {
        area: "s".to_owned(),
        path: "s".to_owned(),
        sha256: "s".to_owned(),
        updated_by_card: Some("s".to_owned()),
        stale: true,
    }
}

pub fn trusted_base() -> TrustedBase {
    TrustedBase {
        acceptance_ref: "s".to_owned(),
        acceptance_count: 1,
        checks: vec!["s".to_owned()],
        judge_vendors: vec!["s".to_owned()],
        stubs_assumptions: vec![message_ref()],
        protected_changes: Some(1),
        false_tests_blocked: Some(1),
    }
}

pub fn spec_amendment() -> SpecAmendment {
    SpecAmendment {
        card_id: "s".to_owned(),
        kind: "s".to_owned(),
        tests: vec!["s".to_owned()],
        evidence: vec![TargetRef::new(Kind::Card, "C00001").unwrap()],
        decided_by: "s".to_owned(),
    }
}

pub fn preview_info() -> PreviewInfo {
    PreviewInfo {
        goal_id: "s".to_owned(),
        path_display: "s".to_owned(),
        run: Some(command_spec()),
        url: Some("s".to_owned()),
        proof: Some(proof_bundle()),
        arena: Some(arena_outcome()),
    }
}

pub fn limit_delta() -> LimitDelta {
    LimitDelta {
        account: "s".to_owned(),
        vendor: "s".to_owned(),
        used_pct_delta: Some(1.5),
    }
}

pub fn model_usage() -> ModelUsage {
    ModelUsage {
        label: "s".to_owned(),
        vendor: "s".to_owned(),
        attempts: 1,
        verdicts: 1,
        confirmed: true,
    }
}

pub fn brief_stats() -> BriefStats {
    BriefStats {
        cards_done: 1,
        cards_total: 1,
        checks_passed: 1,
        merges: 1,
        holds_new: 1,
        duration_s: 1,
        limits: vec![limit_delta()],
        api_usd_est: Some(1.5),
        models: vec![model_usage()],
        check_counts: Some(check_counts()),
        change_size: Some(change_size()),
        pairs: Some(vec![model_pair()]),
    }
}

pub fn model_pair() -> ModelPair {
    ModelPair {
        maker: model_info(),
        judge: model_info(),
        cards: 1,
    }
}

pub fn check_counts() -> CheckCounts {
    CheckCounts {
        passed: 1,
        failed: 1,
        flaky: 1,
        not_run: 1,
    }
}

pub fn change_size() -> ChangeSize {
    ChangeSize {
        files: 1,
        added: 1,
        removed: 1,
    }
}

pub fn landing_state() -> LandingState {
    LandingState {
        target: LandingTarget::ALL[0],
        state: LandingStateKind::ALL[0],
        r#ref: Some("s".to_owned()),
        sha_short: Some("s".to_owned()),
        at: Some(1.5),
    }
}

pub fn brief_item() -> BriefItem {
    BriefItem {
        kind: BriefItemKind::Todo(TodoKind::ALL[0]),
        target: Some(TargetRef::new(Kind::Card, "C00001").unwrap()),
        message: message_ref(),
    }
}

pub fn requirement_result() -> RequirementResult {
    RequirementResult {
        requirement: requirement(),
        status: RequirementStatus::ALL[0],
        card_ids: vec!["s".to_owned()],
        tests: vec![DisplayText::new("t", TextOrigin::Worker)],
    }
}

pub fn judge_note() -> JudgeNote {
    JudgeNote {
        card_id: "s".to_owned(),
        severity: NoteSeverity::ALL[0],
        text: DisplayText::new("t", TextOrigin::Model),
    }
}

pub fn briefing() -> Briefing {
    Briefing {
        briefing_id: "s".to_owned(),
        scope: BriefingScope::ALL[0],
        goal_id: Some("s".to_owned()),
        period_from: 1.5,
        period_to: 1.5,
        stats: brief_stats(),
        outputs: vec![output_block()],
        landing: Some(landing_state()),
        undo_merge_id: Some("s".to_owned()),
        items: vec![brief_item()],
        actions: vec![action_spec()],
        proof: Some(proof_bundle()),
        trusted_base: Some(trusted_base()),
        amendments: vec![spec_amendment()],
        one_way: vec![one_way_flag()],
        lessons: vec![lesson_candidate()],
        idle_rules: vec!["s".to_owned()],
        verify_share: verify_share(),
        requirements: Some(vec![requirement_result()]),
        judge_notes: Some(vec![judge_note()]),
        one_way_left_out: Some(1),
        suites_left_out: Some(vec![suite_left_out()]),
    }
}

pub fn attempt_brief() -> AttemptBrief {
    AttemptBrief {
        attempt_id: "s".to_owned(),
        route: "s".to_owned(),
        model: model_info(),
        outcome: Outcome::Succeeded,
        check_stage: Some("s".to_owned()),
        failed_tests: vec![DisplayText::new("t", TextOrigin::Worker)],
        failed_tests_left_out: Some(1),
        verdict: Some(VerdictValue::Pass),
        verdict_model: Some(model_info()),
        diversity: Some(JudgeDiversity::ALL[0]),
        started_at: 1.5,
        duration_s: 1,
        mode: AttemptMode::ALL[0],
    }
}

pub fn diff_file() -> DiffFile {
    DiffFile {
        path: "s".to_owned(),
        status: "s".to_owned(),
        added: 1,
        removed: 1,
        hunks: DisplayText::new("t", TextOrigin::Model),
        truncated: true,
        card_ids: Some(vec!["s".to_owned()]),
        card_kinds: Some(vec![CardKind::Build]),
    }
}

pub fn diff_view() -> DiffView {
    DiffView {
        base_short: "s".to_owned(),
        head_short: "s".to_owned(),
        files: vec![diff_file()],
        truncated: true,
    }
}

pub fn route_option() -> RouteOption {
    RouteOption {
        offering_id: "s".to_owned(),
        vendor: "s".to_owned(),
        label: message_ref(),
    }
}

pub fn failure_diagnosis() -> FailureDiagnosis {
    FailureDiagnosis {
        card_id: "s".to_owned(),
        lineage_id: "s".to_owned(),
        lineage_name: DisplayText::new("t", TextOrigin::Model),
        hold_kind: HoldKind::CardProblem,
        strikes: 1,
        summary: (message_ref(), message_ref(), message_ref()),
        judge_notes: vec![DisplayText::new("t", TextOrigin::Model)],
        attempts: vec![attempt_brief()],
        diff: diff_view(),
        log_tail: vec![DisplayText::new("t", TextOrigin::Model)],
        routes: vec![route_option()],
        actions: vec![action_spec()],
        blocked_dependents: 1,
        recommended_route: Some(route_option()),
        recommended_reason: Some(message_ref()),
        premise_report: Some(premise_report()),
        same_gate: Some(message_ref()),
        cause_ask: Some(cause_ask()),
    }
}

pub fn peek_entry() -> PeekEntry {
    PeekEntry {
        index: 1,
        at: 1.5,
        kind: "s".to_owned(),
        name: Some("s".to_owned()),
        summary: DisplayText::new("t", TextOrigin::Model),
        is_error: true,
    }
}

pub fn peek_view() -> PeekView {
    PeekView {
        attempt_id: "s".to_owned(),
        card_id: "s".to_owned(),
        model: Some(model_info()),
        entries: vec![peek_entry()],
        next_index: 1,
        raw_pages: 1,
    }
}

pub fn raw_log_page() -> RawLogPage {
    RawLogPage {
        attempt_id: "s".to_owned(),
        // Pages count from 0, so the only page of one is 0 (DESIGN.md §27.10).
        page: 0,
        pages: 1,
        lines: vec![DisplayText::new("t", TextOrigin::Model)],
    }
}

pub fn daemon_spec() -> DaemonSpec {
    DaemonSpec {
        label: "s".to_owned(),
        program_args: vec!["s".to_owned()],
        state_dir: "s".to_owned(),
        keep_alive: true,
    }
}

pub fn daemon_status() -> DaemonStatus {
    DaemonStatus {
        installed: true,
        running: true,
        pid: Some(1),
        last_exit: Some(1),
    }
}

pub fn eta_estimate() -> EtaEstimate {
    EtaEstimate {
        stage: "s".to_owned(),
        elapsed_s: 1,
        min_s: Some(1),
        max_s: Some(1),
        tier: Some(EstimateTier::ALL[0]),
        provisional: true,
        overrun_reason: Some(message_ref()),
        from_history: true,
    }
}

pub fn goal_model_override() -> GoalModelOverride {
    GoalModelOverride {
        preset: ModelPreset::ALL[0],
        enabled_vendors: vec!["s".to_owned()],
        allow_api: true,
        allow_free_tier: true,
        role_pins: BTreeMap::from([("s".to_owned(), "s".to_owned())]),
        auto_adjusted: vec!["s".to_owned()],
        downgraded_same_vendor: true,
    }
}

pub fn personal_skill() -> PersonalSkill {
    PersonalSkill {
        skill_id: "s".to_owned(),
        name: "s".to_owned(),
        source: SkillSource::ALL[0],
        sha256: "s".to_owned(),
        state: SkillState::ALL[0],
        size_bytes: 1,
        host_only_hint: Some(message_ref()),
    }
}

pub fn autocomplete_candidate() -> AutocompleteCandidate {
    AutocompleteCandidate {
        text: "s".to_owned(),
        label: message_ref(),
        source: "s".to_owned(),
    }
}

pub fn card_spec_view() -> CardSpecView {
    CardSpecView {
        goal_id: "s".to_owned(),
        card_id: Some("s".to_owned()),
        cards_json: "s".to_owned(),
        hash: "s".to_owned(),
    }
}

pub fn event_row() -> EventRow {
    EventRow {
        n: 1,
        at: 1.5,
        kind: "s".to_owned(),
        level: Level::Info,
        targets: vec![TargetRef::new(Kind::Card, "C00001").unwrap()],
        text: DisplayText::new("t", TextOrigin::Engine),
    }
}

pub fn event_page() -> EventPage {
    EventPage {
        rows: vec![event_row()],
        before: Some(1),
    }
}

pub fn cause_ask() -> CauseAsk {
    CauseAsk {
        state: CauseAskState::ALL[0],
        asked_at: 1.5,
        explain: Some(cause_explain()),
        failed: Some(message_ref()),
    }
}

pub fn cause_explain() -> CauseExplain {
    CauseExplain {
        card_id: "s".to_owned(),
        model: model_info(),
        summary: DisplayText::new("t", TextOrigin::Model),
        suggested_hint: DisplayText::new("t", TextOrigin::Model),
    }
}

pub fn counterexample() -> Counterexample {
    Counterexample {
        argv: vec!["s".to_owned()],
        observed: DisplayText::new("t", TextOrigin::Model),
        required: DisplayText::new("t", TextOrigin::Model),
        reproduced: Some(true),
    }
}

pub fn premise_broken() -> PremiseBroken {
    PremiseBroken {
        premise: DisplayText::new("t", TextOrigin::Model),
        evidence: DisplayText::new("t", TextOrigin::Model),
        proposal: DisplayText::new("t", TextOrigin::Model),
        counterexample: Some(counterexample()),
        weakens_acceptance: true,
    }
}

pub fn arena_score() -> ArenaScore {
    ArenaScore {
        criterion: DisplayText::new("t", TextOrigin::Model),
        scores: (1, 1),
    }
}

pub fn arena_outcome() -> ArenaOutcome {
    ArenaOutcome {
        goal_id: "s".to_owned(),
        card_id: "s".to_owned(),
        question: DisplayText::new("t", TextOrigin::Model),
        attempt_ids: ("s".to_owned(), "s".to_owned()),
        bundle_ids: ("s".to_owned(), "s".to_owned()),
        rubric: vec![arena_score()],
        judge: Some(model_info()),
        winner: Some(1),
        by: Some("s".to_owned()),
        graft: vec![DisplayText::new("t", TextOrigin::Model)],
    }
}

pub fn ux_event_body_all() -> Vec<UxEventBody> {
    vec![
        UxEventBody::Heartbeat {},
        UxEventBody::ResyncRequired {
            reason: "s".to_owned(),
        },
        UxEventBody::EngineHealth {
            engine: engine_health(),
        },
        UxEventBody::ModesChanged { modes: modes() },
        UxEventBody::Orchestration {
            orchestration: orchestration_view(),
        },
        UxEventBody::Counters {
            counters: counters(),
        },
        UxEventBody::Limits {
            limits: vec![limit_row()],
        },
        UxEventBody::LimitUpsert { limit: limit_row() },
        UxEventBody::Places {
            places: vec![place_row()],
        },
        UxEventBody::GoalUpsert { goal: goal_row() },
        UxEventBody::GoalPhase {
            goal_id: "s".to_owned(),
            phase: GoalPhase::ALL[0],
            prev: GoalPhase::ALL[0],
        },
        UxEventBody::CardUpsert { card: card_row() },
        UxEventBody::CardRemoved {
            card_id: "s".to_owned(),
        },
        UxEventBody::Activity {
            card_id: "s".to_owned(),
            attempt_id: "s".to_owned(),
            line: activity_line(),
        },
        UxEventBody::TodoUpsert { item: todo_item() },
        UxEventBody::TodoRemoved {
            item_id: "s".to_owned(),
        },
        UxEventBody::Phase0Update {
            session: phase0_session(),
        },
        UxEventBody::Countdown {
            goal_id: "s".to_owned(),
            purpose: "s".to_owned(),
            deadline_at: Some(1.5),
        },
        UxEventBody::PrepareProgress {
            goal_id: "s".to_owned(),
            step: PrepareStep::ALL[0],
            status: StepStatus::ALL[0],
            detail: Some(message_ref()),
            suites_left_out: Some(vec![suite_left_out()]),
        },
        UxEventBody::Receipt {
            receipt_id: "s".to_owned(),
            goal_id: "s".to_owned(),
            state: "s".to_owned(),
            affected_cards: vec!["s".to_owned()],
            message: message_ref(),
        },
        UxEventBody::M1PreviewReady {
            goal_id: "s".to_owned(),
            preview: preview_info(),
        },
        UxEventBody::BriefingReady {
            briefing_id: "s".to_owned(),
            scope: BriefingScope::ALL[0],
            goal_id: Some("s".to_owned()),
        },
        UxEventBody::Merged {
            merge_id: "s".to_owned(),
            card_id: "s".to_owned(),
            goal_id: "s".to_owned(),
            repo_id: "s".to_owned(),
            short_sha: "s".to_owned(),
        },
        UxEventBody::Landing {
            goal_id: "s".to_owned(),
            landing_seq: 1,
            target: LandingTarget::ALL[0],
            state: LandingStateKind::ALL[0],
        },
        UxEventBody::Undo {
            goal_id: "s".to_owned(),
            merge_id: "s".to_owned(),
            state: "s".to_owned(),
        },
        UxEventBody::Banner { banner: banner() },
        UxEventBody::ProofReady {
            goal_id: "s".to_owned(),
            milestone: Milestone::ALL[0],
            bundle_id: "s".to_owned(),
            card_id: Some("s".to_owned()),
        },
        UxEventBody::LessonSuggested {
            lesson_id: "s".to_owned(),
        },
        UxEventBody::PremiseReviewStarted {
            card_id: "s".to_owned(),
            attempt_id: "s".to_owned(),
        },
        UxEventBody::ArenaStarted {
            goal_id: "s".to_owned(),
            card_id: "s".to_owned(),
            attempt_ids: ("s".to_owned(), "s".to_owned()),
        },
        UxEventBody::ArenaDecided {
            goal_id: "s".to_owned(),
            card_id: "s".to_owned(),
            winner: Some(1),
            by: Some("s".to_owned()),
            graft_card_id: Some("s".to_owned()),
        },
    ]
}

pub fn ux_event_body() -> UxEventBody {
    ux_event_body_all().remove(0)
}

pub fn action_params_all() -> Vec<ActionParams> {
    vec![
        ActionParams::Phase0Start {
            text: "s".to_owned(),
            attachments: vec![attachment_in()],
            folder_choice: "s".to_owned(),
            approval_mode: Some(ApprovalMode::ALL[0]),
        },
        ActionParams::Phase0Answer {
            question_id: "s".to_owned(),
            choice: AnswerChoice::ALL[0],
            free_text: Some("s".to_owned()),
        },
        ActionParams::Phase0QuestionsDone {},
        ActionParams::Phase0Cancel {},
        ActionParams::GoalSetApprovalMode {
            goal_id: "s".to_owned(),
            mode: ApprovalMode::ALL[0],
        },
        ActionParams::BlueprintConfirm {},
        ActionParams::BlueprintRevise {
            text: "s".to_owned(),
        },
        ActionParams::BlueprintExport {},
        ActionParams::BlueprintReplace {
            base_version: 1,
            toml: "s".to_owned(),
            markdown: "s".to_owned(),
        },
        ActionParams::BlueprintSet {
            field: "s".to_owned(),
            value: Scalar::Int(1),
        },
        ActionParams::BlueprintSetPlaybook {
            playbook: PlaybookKind::ALL[0],
        },
        ActionParams::BlueprintCancel {},
        ActionParams::PrepareRetry {},
        ActionParams::PrepareFixAuto {},
        ActionParams::PrepareBackToBlueprint {},
        ActionParams::PrepareCancel {},
        ActionParams::LaunchNow {},
        ActionParams::LaunchHold {},
        ActionParams::LaunchSeedOnly {},
        ActionParams::LaunchRevise {
            text: "s".to_owned(),
        },
        ActionParams::LaunchReplaceCards {
            cards_json: "s".to_owned(),
            base_hash: Some("s".to_owned()),
        },
        ActionParams::FeedbackSubmit {
            goal_id: "s".to_owned(),
            text: "s".to_owned(),
        },
        ActionParams::PackageDecide {
            request_id: "s".to_owned(),
            decision: "s".to_owned(),
        },
        ActionParams::SkillsConfirm {
            skill_ids: vec!["s".to_owned()],
            sha256s: vec!["s".to_owned()],
        },
        ActionParams::LessonAccept {
            lesson_id: "s".to_owned(),
        },
        ActionParams::LessonDismiss {
            lesson_id: "s".to_owned(),
        },
        ActionParams::ProofOpen {
            artifact_id: "s".to_owned(),
        },
        ActionParams::ProofRerun {
            bundle_id: "s".to_owned(),
        },
        ActionParams::ProofFixCard {
            bundle_id: "s".to_owned(),
        },
        ActionParams::ArenaPick {
            goal_id: "s".to_owned(),
            option: 1,
        },
        ActionParams::ArenaDropGraft {
            goal_id: "s".to_owned(),
        },
        ActionParams::OneWayApprove {
            card_id: "s".to_owned(),
        },
        ActionParams::OneWayHold {
            card_id: "s".to_owned(),
        },
        ActionParams::HillclimbDecide {
            goal_id: "s".to_owned(),
            choice: "s".to_owned(),
        },
        ActionParams::HoldRetryHint {
            card_id: "s".to_owned(),
            hint: "s".to_owned(),
        },
        ActionParams::HoldRetryRoute {
            card_id: "s".to_owned(),
            offering_id: "s".to_owned(),
        },
        ActionParams::HoldEditCard {
            card_id: "s".to_owned(),
            card_json: "s".to_owned(),
            base_hash: Some("s".to_owned()),
        },
        ActionParams::HoldAcceptReplan {
            card_id: "s".to_owned(),
        },
        ActionParams::HoldSkipCard {
            card_id: "s".to_owned(),
        },
        ActionParams::HoldOpenWorkspace {
            card_id: "s".to_owned(),
        },
        ActionParams::HoldWorkspaceDone {
            card_id: "s".to_owned(),
            note: Some("s".to_owned()),
        },
        ActionParams::LandingApply {
            goal_id: "s".to_owned(),
            target: LandingTarget::ALL[0],
            branch: Some("s".to_owned()),
        },
        ActionParams::Se4Decide {
            item_id: "s".to_owned(),
            decision: "s".to_owned(),
        },
        ActionParams::UndoLastMerge {
            goal_id: Some("s".to_owned()),
            repo_id: Some("s".to_owned()),
        },
        ActionParams::GoalFollowup {
            goal_id: "s".to_owned(),
        },
        ActionParams::Stop {
            scope: "s".to_owned(),
            target: Some("s".to_owned()),
        },
        ActionParams::Pause {
            scope: "s".to_owned(),
            target: Some("s".to_owned()),
        },
        ActionParams::Resume {
            scope: "s".to_owned(),
            target: Some("s".to_owned()),
        },
        ActionParams::RecoveryResume {
            goal_ids: vec!["s".to_owned()],
        },
        ActionParams::ExitChoice {
            choice: "s".to_owned(),
        },
        ActionParams::SettingsSet {
            key: SettingKey::ALL[0],
            value: Scalar::Int(1),
        },
        ActionParams::SettingsPromote {
            step: PromoteStep::ALL[0],
        },
        ActionParams::CredConnect {
            harness: "s".to_owned(),
        },
        ActionParams::CliRecheck {
            harness: "s".to_owned(),
        },
        ActionParams::OfferingEnable {
            offering_id: "s".to_owned(),
        },
        ActionParams::OfferingDisable {
            offering_id: "s".to_owned(),
        },
        ActionParams::ControlApply {
            plan_hash: "s".to_owned(),
        },
        ActionParams::BriefingMarkRead {
            briefing_id: "s".to_owned(),
        },
        ActionParams::TodoDismiss {
            item_id: "s".to_owned(),
        },
        ActionParams::Confirm {
            challenge_id: "s".to_owned(),
        },
        ActionParams::HoldAskAi {
            card_id: "s".to_owned(),
        },
        ActionParams::CardSetModel {
            card_id: "s".to_owned(),
            offering_id: "s".to_owned(),
        },
        ActionParams::GoalSetModels {
            goal_id: "s".to_owned(),
            r#override: goal_model_override(),
        },
        ActionParams::UndoGoal {
            goal_id: "s".to_owned(),
        },
        ActionParams::SkillSetExcluded {
            skill_id: "s".to_owned(),
            excluded: true,
        },
        ActionParams::SettingsSetList {
            key: SettingKey::QuotaSaveOrder,
            values: vec!["s".to_owned()],
        },
        ActionParams::SettingsPin {
            role: "s".to_owned(),
            offering_id: Some("s".to_owned()),
        },
        ActionParams::BlueprintHold {
            goal_id: "s".to_owned(),
        },
        ActionParams::GoalCancel {
            goal_id: "s".to_owned(),
        },
        ActionParams::GoalAcceptSingleJudge {
            goal_id: "s".to_owned(),
        },
        ActionParams::HoldRetryGroup {
            card_ids: vec!["s".to_owned()],
        },
        ActionParams::CardStart {
            card_json: "s".to_owned(),
            folder_choice: "s".to_owned(),
            approval_mode: Some(ApprovalMode::ALL[0]),
        },
    ]
}

pub fn action_params() -> ActionParams {
    action_params_all().remove(0)
}

pub fn action_result_all() -> Vec<ActionResult> {
    vec![
        ActionResult::Goal {
            goal_id: "s".to_owned(),
        },
        ActionResult::BlueprintExport {
            version: 1,
            toml: "s".to_owned(),
            markdown: "s".to_owned(),
        },
        ActionResult::Violations {
            violations: vec![violation()],
        },
        ActionResult::ProofFilePath {
            path: "s".to_owned(),
        },
        ActionResult::WorkspacePath {
            path: "s".to_owned(),
            put_back: Some(vec!["s".to_owned()]),
            put_back_left_out: Some(1),
            moved_to: Some("s".to_owned()),
        },
        ActionResult::SuspendCommand {
            argv: vec!["s".to_owned()],
            hint: message_ref(),
        },
        ActionResult::CliDetect {
            detect: cli_detect(),
        },
        ActionResult::PromoteGuide {
            steps: vec![promote_step_state()],
        },
        ActionResult::CauseExplain {
            explain: cause_explain(),
        },
    ]
}

pub fn action_result() -> ActionResult {
    action_result_all().remove(0)
}

pub fn junit_expect() -> JunitExpect {
    JunitExpect {
        tests_min: 1,
        failed: 1,
        skipped: 1,
    }
}

pub fn attachment_in() -> AttachmentIn {
    AttachmentIn {
        name: "s".to_owned(),
        text: "s".to_owned(),
    }
}

pub fn notification() -> Notification {
    Notification {
        title: message_ref(),
        item_id: "s".to_owned(),
        level: Level::Info,
    }
}

pub fn ux_event() -> UxEvent {
    UxEvent {
        run_id: "s".to_owned(),
        seq: 1,
        at: 1.5,
        body: ux_event_body(),
    }
}

/// Every number field of every contract type refuses NaN or Infinity when encoding.
pub fn check_every_number_field() {
    super::checks::refuses_to_encode("StopState.since", &{
        let mut v = stop_state();
        v.since = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("EngineHealth.started_at", &{
        let mut v = engine_health();
        v.started_at = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("EngineHealth.heartbeat_age_s", &{
        let mut v = engine_health();
        v.heartbeat_age_s = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("LimitObservation.used_frac", &{
        let mut v = limit_observation();
        v.used_frac = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("LimitObservation.resets_at", &{
        let mut v = limit_observation();
        v.resets_at = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("LimitObservation.observed_at", &{
        let mut v = limit_observation();
        v.observed_at = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("LimitRow.used_pct", &{
        let mut v = limit_row();
        v.used_pct = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("LimitRow.resets_at", &{
        let mut v = limit_row();
        v.resets_at = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("LimitRow.observed_at", &{
        let mut v = limit_row();
        v.observed_at = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("GoalRow.started_at", &{
        let mut v = goal_row();
        v.started_at = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("GoalRow.updated_at", &{
        let mut v = goal_row();
        v.updated_at = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("ActivityLine.at", &{
        let mut v = activity_line();
        v.at = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("HoldBrief.since", &{
        let mut v = hold_brief();
        v.since = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("CardRow.retry_at", &{
        let mut v = card_row();
        v.retry_at = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("StalledCard.retry_at", &{
        let mut v = stalled_card();
        v.retry_at = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("PlaceRow.free_gib", &{
        let mut v = place_row();
        v.free_gib = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("PlaceRow.free_disk_gib", &{
        let mut v = place_row();
        v.free_disk_gib = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("OrchestrationView.effective_width", &{
        let mut v = orchestration_view();
        v.effective_width = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("CommanderView.context_pct", &{
        let mut v = commander_view();
        v.context_pct = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("CommanderView.last_turn_at", &{
        let mut v = commander_view();
        v.last_turn_at = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("VerifyShare.target", &{
        let mut v = verify_share();
        v.target = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("VerifyShare.actual", &{
        let mut v = verify_share();
        v.actual = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("Banner.expires_at", &{
        let mut v = banner();
        v.expires_at = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("Snapshot.at", &{
        let mut v = snapshot();
        v.at = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("TodoItem.created_at", &{
        let mut v = todo_item();
        v.created_at = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("StatusJson.at", &{
        let mut v = status_json();
        v.at = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("ConfirmChallenge.expires_at", &{
        let mut v = confirm_challenge();
        v.expires_at = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("HillclimbStop.target", &{
        let mut v = hillclimb_stop();
        v.target = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("ConfirmInfo.at", &{
        let mut v = confirm_info();
        v.at = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("Blueprint.created_at", &{
        let mut v = blueprint();
        v.created_at = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("Phase0Session.countdown_deadline", &{
        let mut v = phase0_session();
        v.countdown_deadline = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("Improvement.k", &{
        let mut v = improvement();
        v.k = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("MetricCheck.baseline", &{
        let mut v = metric_check();
        v.baseline = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("RatchetBaseline.updated_at", &{
        let mut v = ratchet_baseline();
        v.updated_at = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("RepoProfile.confirmed_at", &{
        let mut v = repo_profile();
        v.confirmed_at = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("DockerDetect.memory_gib", &{
        let mut v = docker_detect();
        v.memory_gib = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("DetectReport.at", &{
        let mut v = detect_report();
        v.at = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("DoctorReport.at", &{
        let mut v = doctor_report();
        v.at = f64::INFINITY;
        v
    });
    super::checks::refuses_to_encode("MlBlock.baseline", &{
        let mut v = ml_block();
        v.baseline = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("MlBlock.score_mean", &{
        let mut v = ml_block();
        v.score_mean = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("MlBlock.score_std", &{
        let mut v = ml_block();
        v.score_std = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("MetricValue.value", &{
        let mut v = metric_value();
        v.value = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("MetricValue.baseline", &{
        let mut v = metric_value();
        v.baseline = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("MetricValue.noise_band", &{
        let mut v = metric_value();
        v.noise_band = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("ProofBundle.created_at", &{
        let mut v = proof_bundle();
        v.created_at = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("LimitDelta.used_pct_delta", &{
        let mut v = limit_delta();
        v.used_pct_delta = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("BriefStats.api_usd_est", &{
        let mut v = brief_stats();
        v.api_usd_est = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("LandingState.at", &{
        let mut v = landing_state();
        v.at = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("Briefing.period_from", &{
        let mut v = briefing();
        v.period_from = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("Briefing.period_to", &{
        let mut v = briefing();
        v.period_to = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("AttemptBrief.started_at", &{
        let mut v = attempt_brief();
        v.started_at = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("PeekEntry.at", &{
        let mut v = peek_entry();
        v.at = f64::NAN;
        v
    });
    super::checks::refuses_to_encode(
        "UxEventBody::Countdown.deadline_at",
        &UxEventBody::Countdown {
            goal_id: "s".to_owned(),
            purpose: "s".to_owned(),
            deadline_at: Some(f64::INFINITY),
        },
    );
    super::checks::refuses_to_encode("PlanningWait.retry_at", &{
        let mut v = planning_wait();
        v.retry_at = Some(f64::INFINITY);
        v
    });
    super::checks::refuses_to_encode("SuiteLeftOut.checked_at", &{
        let mut v = suite_left_out();
        v.checked_at = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("StageRun.started_at", &{
        let mut v = stage_run();
        v.started_at = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("CauseAsk.asked_at", &{
        let mut v = cause_ask();
        v.asked_at = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("EventRow.at", &{
        let mut v = event_row();
        v.at = f64::NAN;
        v
    });
    super::checks::refuses_to_encode("UxEvent.at", &{
        let mut v = ux_event();
        v.at = f64::NAN;
        v
    });
}

/// Runs the generic checks of tests/contract_types.rs on every generated type.
pub fn check_every_type() {
    super::checks::check_struct::<MessageRef>(&message_ref(), &["args", "text_args"]);
    super::checks::check_struct::<PlainMessageRef>(&plain_message_ref(), &["args"]);
    super::checks::check_enum::<RunMode>(&RunMode::ALL.map(|v| (v, v.as_str())));
    super::checks::check_enum::<ApprovalMode>(&ApprovalMode::ALL.map(|v| (v, v.as_str())));
    super::checks::check_enum::<JudgeDiversity>(&JudgeDiversity::ALL.map(|v| (v, v.as_str())));
    super::checks::check_enum::<EngineState>(&EngineState::ALL.map(|v| (v, v.as_str())));
    super::checks::check_enum::<LeaseState>(&LeaseState::ALL.map(|v| (v, v.as_str())));
    super::checks::check_enum::<GoalPhase>(&GoalPhase::ALL.map(|v| (v, v.as_str())));
    super::checks::check_enum::<Milestone>(&Milestone::ALL.map(|v| (v, v.as_str())));
    super::checks::check_enum::<Locale>(&Locale::ALL.map(|v| (v, v.as_str())));
    super::checks::check_enum::<PlaybookKind>(&PlaybookKind::ALL.map(|v| (v, v.as_str())));
    super::checks::check_enum::<OneWayKind>(&OneWayKind::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<OneWayFlag>(&one_way_flag(), &["approval", "paths_left_out"]);
    super::checks::check_struct::<Modes>(&modes(), &[]);
    super::checks::check_struct::<StopState>(&stop_state(), &[]);
    super::checks::check_struct::<EngineHealth>(&engine_health(), &[]);
    super::checks::check_struct::<Counters>(&counters(), &[]);
    super::checks::check_enum::<QuotaSource>(&QuotaSource::ALL.map(|v| (v, v.as_str())));
    super::checks::check_enum::<QuotaKnowledge>(&QuotaKnowledge::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<LimitObservation>(&limit_observation(), &[]);
    super::checks::check_struct::<LimitRow>(&limit_row(), &[]);
    super::checks::check_struct::<MilestoneRow>(&milestone_row(), &[]);
    super::checks::check_enum::<GoalOrigin>(&GoalOrigin::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<GoalRow>(
        &goal_row(),
        &["eta", "stage", "single_judge", "origin"],
    );
    super::checks::check_enum::<ActivityVerb>(&ActivityVerb::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<ActivityLine>(&activity_line(), &[]);
    super::checks::check_struct::<HoldBrief>(&hold_brief(), &[]);
    super::checks::check_struct::<CardRow>(
        &card_row(),
        &[
            "arena_peer",
            "one_way",
            "hold_reason",
            "retry_at",
            "stall",
            "eta",
            "size_raised",
            "cause_ask",
        ],
    );
    super::checks::check_enum::<CardSize>(&CardSize::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<SizeRaise>(&size_raise(), &[]);
    super::checks::check_struct::<StallReason>(&stall_reason(), &[]);
    super::checks::check_struct::<StalledCard>(&stalled_card(), &[]);
    super::checks::check_struct::<PlaceRow>(&place_row(), &["free_disk_gib"]);
    super::checks::check_enum::<ModelConfidence>(&ModelConfidence::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<ModelInfo>(&model_info(), &[]);
    super::checks::check_struct::<RouteSkip>(&route_skip(), &[]);
    super::checks::check_struct::<RoleRouteView>(&role_route_view(), &[]);
    super::checks::check_enum::<CommanderState>(&CommanderState::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<CommanderView>(&commander_view(), &[]);
    super::checks::check_struct::<ModelCount>(&model_count(), &[]);
    super::checks::check_struct::<VerifyShare>(&verify_share(), &[]);
    super::checks::check_struct::<OrchestrationView>(&orchestration_view(), &["effective_width"]);
    super::checks::check_struct::<RecoveryBanner>(&recovery_banner(), &[]);
    super::checks::check_struct::<Banner>(&banner(), &[]);
    super::checks::check_struct::<Snapshot>(&snapshot(), &[]);
    super::checks::check_enum::<Urgency>(&Urgency::ALL.map(|v| (v, v.as_str())));
    super::checks::check_enum::<TodoKind>(&TodoKind::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<ChoiceOption>(&choice_option(), &[]);
    super::checks::check_struct::<ParamSpec>(&param_spec(), &["max_len", "choices"]);
    super::checks::check_struct::<ActionSpec>(&action_spec(), &["query", "copy", "params"]);
    super::checks::check_struct::<ActionSpec>(&action_spec_query(), &["action", "copy", "params"]);
    super::checks::check_struct::<ActionSpec>(&action_spec_copy(), &["action", "query", "params"]);
    super::checks::check_struct::<PremiseReport>(&premise_report(), &[]);
    super::checks::check_struct::<ProofFailedRef>(&proof_failed_ref(), &[]);
    super::checks::check_struct::<ControlApplyRef>(&control_apply_ref(), &[]);
    super::checks::check_struct::<TodoItem>(
        &todo_item(),
        &[
            "premise_report",
            "one_way",
            "package",
            "proof",
            "control_apply",
            "covers",
            "repo_changes",
            "route_off",
            "violations",
        ],
    );
    super::checks::check_struct::<TodoBoard>(&todo_board(), &[]);
    super::checks::check_struct::<GoalStatus>(&goal_status(), &[]);
    super::checks::check_struct::<TodoBrief>(&todo_brief(), &[]);
    super::checks::check_struct::<StatusJson>(&status_json(), &["stalled"]);
    super::checks::check_struct::<ActionRequest>(&action_request(), &[]);
    super::checks::check_struct::<BlueprintRef>(&blueprint_ref(), &[]);
    super::checks::check_struct::<Expect>(
        &expect(),
        &["snapshot_seq", "item_version", "blueprint", "merge_id"],
    );
    super::checks::check_enum::<ActionStatus>(&ActionStatus::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<Receipt>(&receipt(), &[]);
    super::checks::check_struct::<ActionError>(&action_error(), &[]);
    super::checks::check_struct::<ConfirmChallenge>(&confirm_challenge(), &[]);
    super::checks::check_struct::<ActionResponse>(
        &action_response(),
        &["receipt", "error", "challenge", "effects", "result"],
    );
    super::checks::check_enum::<QuestionTopic>(&QuestionTopic::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<QuestionOption>(&question_option(), &[]);
    super::checks::check_enum::<AnswerChoice>(&AnswerChoice::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<Answer>(&answer(), &["free_text"]);
    super::checks::check_struct::<Question>(&question(), &[]);
    super::checks::check_enum::<FolderKind>(&FolderKind::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<FolderInfo>(&folder_info(), &[]);
    super::checks::check_struct::<AttachmentRef>(&attachment_ref(), &[]);
    super::checks::check_enum::<ArtifactForm>(&ArtifactForm::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<FreeSection>(&free_section(), &[]);
    super::checks::check_struct::<FreeDesign>(&free_design(), &[]);
    super::checks::check_enum::<SkeletonKind>(&SkeletonKind::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<SkeletonEntry>(&skeleton_entry(), &["layer"]);
    super::checks::check_enum::<LandingTarget>(&LandingTarget::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<LandingPlan>(&landing_plan(), &["remote_public"]);
    super::checks::check_enum::<LimitPreset>(&LimitPreset::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<LimitPlan>(&limit_plan(), &[]);
    super::checks::check_struct::<WorkZone>(&work_zone(), &[]);
    super::checks::check_enum::<MilestoneRole>(&MilestoneRole::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<HillclimbStop>(&hillclimb_stop(), &[]);
    super::checks::check_struct::<MilestonePlan>(&milestone_plan(), &["proofs", "hillclimb"]);
    super::checks::check_struct::<WorkPlan>(&work_plan(), &[]);
    super::checks::check_struct::<CommonContracts>(&common_contracts(), &[]);
    super::checks::check_struct::<ArenaSpec>(&arena_spec(), &[]);
    super::checks::check_enum::<GuardrailKind>(&GuardrailKind::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<GuardrailSpec>(&guardrail_spec(), &["warn_until"]);
    super::checks::check_struct::<StateEdge>(&state_edge(), &["required"]);
    super::checks::check_struct::<Violation>(&violation(), &["reason"]);
    super::checks::check_struct::<ConfirmInfo>(&confirm_info(), &[]);
    super::checks::check_struct::<Requirement>(&requirement(), &[]);
    super::checks::check_struct::<Blueprint>(
        &blueprint(),
        &["requirements", "follows_goal", "one_way"],
    );
    super::checks::check_enum::<PrepareStep>(&PrepareStep::ALL.map(|v| (v, v.as_str())));
    super::checks::check_enum::<StepStatus>(&StepStatus::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<PrepareProgress>(
        &prepare_progress(),
        &["skipped_detail", "suites_left_out"],
    );
    super::checks::check_enum::<LeftOutReason>(&LeftOutReason::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<SuiteLeftOut>(&suite_left_out(), &[]);
    super::checks::check_struct::<FailureMenu>(&failure_menu(), &[]);
    super::checks::check_struct::<PlanCard>(
        &plan_card(),
        &[
            "arena",
            "requirement_ids",
            "difficulty",
            "route",
            "model",
            "skills",
            "notes",
        ],
    );
    super::checks::check_struct::<PlanPreview>(&plan_preview(), &["one_way"]);
    super::checks::check_struct::<PlaybookGuess>(&playbook_guess(), &[]);
    super::checks::check_struct::<PlanningWait>(&planning_wait(), &[]);
    super::checks::check_struct::<StageRun>(&stage_run(), &[]);
    super::checks::check_struct::<Phase0Session>(
        &phase0_session(),
        &["playbook_guess", "waiting", "running"],
    );
    super::checks::check_enum::<NetworkNeed>(&NetworkNeed::ALL.map(|v| (v, v.as_str())));
    super::checks::check_enum::<GpuNeed>(&GpuNeed::ALL.map(|v| (v, v.as_str())));
    super::checks::check_enum::<CheckScope>(&CheckScope::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<EnvVar>(&env_var(), &[]);
    super::checks::check_struct::<CommandSpec>(&command_spec(), &["cwd", "env"]);
    super::checks::check_struct::<JUnitCheck>(&j_unit_check(), &[]);
    super::checks::check_struct::<HttpProbe>(&http_probe(), &[]);
    super::checks::check_struct::<SmokeHttpCheck>(&smoke_http_check(), &[]);
    super::checks::check_struct::<SmokeCliCheck>(&smoke_cli_check(), &[]);
    super::checks::check_struct::<ScorerRef>(&scorer_ref(), &[]);
    super::checks::check_struct::<DatasetRef>(&dataset_ref(), &[]);
    super::checks::check_struct::<Improvement>(&improvement(), &["k"]);
    super::checks::check_struct::<FoldPlan>(&fold_plan(), &[]);
    super::checks::check_enum::<MetricScoring>(&MetricScoring::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<MetricCheck>(&metric_check(), &[]);
    super::checks::check_struct::<ArtifactCheck>(&artifact_check(), &[]);
    super::checks::check_struct::<GuardrailCheck>(&guardrail_check(), &[]);
    super::checks::check_union::<Check>(&check_all(), &[&[], &[], &[], &[], &[], &[]]);
    super::checks::check_struct::<RatchetCount>(&ratchet_count(), &[]);
    super::checks::check_struct::<RatchetBaseline>(&ratchet_baseline(), &[]);
    super::checks::check_enum::<ProofPath>(&ProofPath::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<UiStep>(&ui_step(), &[]);
    super::checks::check_struct::<DomExpect>(&dom_expect(), &[]);
    super::checks::check_struct::<SubmissionLimits>(&submission_limits(), &[]);
    super::checks::check_struct::<ProofExpect>(
        &proof_expect(),
        &[
            "http",
            "dom",
            "exit_code",
            "stdout_contains",
            "metric_check",
            "limits",
        ],
    );
    super::checks::check_struct::<ProofStep>(&proof_step(), &["ui", "stdin", "transitions"]);
    super::checks::check_enum::<BasePolarity>(&BasePolarity::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<FeatureArea>(&feature_area(), &[]);
    super::checks::check_struct::<FeatureMapChecks>(
        &feature_map_checks(),
        &["format_blocking", "stale_to_judge", "max_bytes"],
    );
    super::checks::check_struct::<VerificationSpec>(&verification_spec(), &[]);
    super::checks::check_enum::<Ecosystem>(&Ecosystem::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<Toolchain>(&toolchain(), &[]);
    super::checks::check_struct::<PackageSpec>(&package_spec(), &["request_id"]);
    super::checks::check_enum::<PackageChange>(&PackageChange::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<PackageRequest>(&package_request(), &[]);
    super::checks::check_struct::<LocalEnv>(&local_env(), &[]);
    super::checks::check_struct::<DockerEnv>(&docker_env(), &[]);
    super::checks::check_struct::<EnvPolicy>(&env_policy(), &[]);
    super::checks::check_struct::<NetworkPolicy>(&network_policy(), &[]);
    super::checks::check_struct::<GpuPolicy>(&gpu_policy(), &[]);
    super::checks::check_struct::<MockBoundary>(&mock_boundary(), &[]);
    super::checks::check_struct::<EnvConfig>(&env_config(), &[]);
    super::checks::check_struct::<RemoteInfo>(&remote_info(), &[]);
    super::checks::check_struct::<GuardrailTool>(&guardrail_tool(), &[]);
    super::checks::check_struct::<RepoProfile>(&repo_profile(), &[]);
    super::checks::check_enum::<LoginState>(&LoginState::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<CliDetect>(&cli_detect(), &[]);
    super::checks::check_struct::<DockerDetect>(&docker_detect(), &[]);
    super::checks::check_struct::<PlatformInfo>(&platform_info(), &[]);
    super::checks::check_struct::<TerminalInfo>(&terminal_info(), &[]);
    super::checks::check_struct::<Blocker>(&blocker(), &[]);
    super::checks::check_struct::<RouteProposal>(&route_proposal(), &[]);
    super::checks::check_struct::<OnboardProposal>(&onboard_proposal(), &[]);
    super::checks::check_struct::<DetectReport>(&detect_report(), &[]);
    super::checks::check_struct::<DoctorFinding>(&doctor_finding(), &[]);
    super::checks::check_struct::<DoctorReport>(&doctor_report(), &[]);
    super::checks::check_enum::<SettingKey>(&SettingKey::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<SettingOption>(&setting_option(), &["entry"]);
    super::checks::check_struct::<SettingRow>(&setting_row(), &["list", "map"]);
    super::checks::check_struct::<SettingRow>(&setting_row_list(), &["list", "map"]);
    super::checks::check_enum::<PromoteStep>(&PromoteStep::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<PromoteStepState>(&promote_step_state(), &[]);
    super::checks::check_struct::<SettingsView>(&settings_view(), &[]);
    super::checks::check_struct::<WebBlock>(&web_block(), &[]);
    super::checks::check_struct::<CliBlock>(&cli_block(), &[]);
    super::checks::check_struct::<MlBlock>(&ml_block(), &[]);
    super::checks::check_struct::<LibraryBlock>(&library_block(), &[]);
    super::checks::check_struct::<ArtifactRow>(&artifact_row(), &[]);
    super::checks::check_struct::<GenericBlock>(&generic_block(), &[]);
    super::checks::check_union::<OutputBlock>(&output_block_all(), &[&[], &[], &[], &[], &[]]);
    super::checks::check_enum::<ProofKind>(&ProofKind::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<MetricValue>(&metric_value(), &[]);
    super::checks::check_struct::<ProofArtifact>(&proof_artifact(), &[]);
    super::checks::check_struct::<ProofBundle>(&proof_bundle(), &[]);
    super::checks::check_enum::<GuardKind>(&GuardKind::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<LessonCandidate>(&lesson_candidate(), &[]);
    super::checks::check_struct::<FeatureMapRef>(&feature_map_ref(), &[]);
    super::checks::check_struct::<TrustedBase>(
        &trusted_base(),
        &["protected_changes", "false_tests_blocked"],
    );
    super::checks::check_struct::<SpecAmendment>(&spec_amendment(), &[]);
    super::checks::check_struct::<PreviewInfo>(&preview_info(), &[]);
    super::checks::check_struct::<LimitDelta>(&limit_delta(), &[]);
    super::checks::check_struct::<ModelUsage>(&model_usage(), &[]);
    super::checks::check_struct::<BriefStats>(
        &brief_stats(),
        &["check_counts", "change_size", "pairs"],
    );
    super::checks::check_struct::<ModelPair>(&model_pair(), &[]);
    super::checks::check_struct::<CheckCounts>(&check_counts(), &[]);
    super::checks::check_struct::<ChangeSize>(&change_size(), &[]);
    super::checks::check_enum::<LandingStateKind>(&LandingStateKind::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<LandingState>(&landing_state(), &[]);
    super::checks::check_enum::<BriefingScope>(&BriefingScope::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<BriefItem>(&brief_item(), &[]);
    // `kind` is a to-do kind, or another engine word for a briefing-only item (§27.10).
    super::checks::check_struct::<BriefItem>(
        &BriefItem {
            kind: BriefItemKind::Other("s".to_owned()),
            ..brief_item()
        },
        &[],
    );
    super::checks::check_enum::<RequirementStatus>(
        &RequirementStatus::ALL.map(|v| (v, v.as_str())),
    );
    super::checks::check_struct::<RequirementResult>(&requirement_result(), &[]);
    super::checks::check_enum::<NoteSeverity>(&NoteSeverity::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<JudgeNote>(&judge_note(), &[]);
    super::checks::check_struct::<Briefing>(
        &briefing(),
        &[
            "requirements",
            "judge_notes",
            "one_way_left_out",
            "suites_left_out",
        ],
    );
    super::checks::check_struct::<AttemptBrief>(&attempt_brief(), &["failed_tests_left_out"]);
    super::checks::check_struct::<DiffFile>(&diff_file(), &["card_ids", "card_kinds"]);
    super::checks::check_struct::<DiffView>(&diff_view(), &[]);
    super::checks::check_struct::<RouteOption>(&route_option(), &[]);
    super::checks::check_enum::<CauseAskState>(&CauseAskState::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<CauseAsk>(&cause_ask(), &[]);
    super::checks::check_struct::<FailureDiagnosis>(&failure_diagnosis(), &["cause_ask"]);
    super::checks::check_struct::<PeekEntry>(&peek_entry(), &[]);
    super::checks::check_struct::<PeekView>(&peek_view(), &[]);
    super::checks::check_struct::<RawLogPage>(&raw_log_page(), &[]);
    super::checks::check_struct::<CardSpecView>(&card_spec_view(), &[]);
    super::checks::check_struct::<EventRow>(&event_row(), &[]);
    super::checks::check_struct::<EventPage>(&event_page(), &[]);
    super::checks::check_struct::<DaemonSpec>(&daemon_spec(), &[]);
    super::checks::check_struct::<DaemonStatus>(&daemon_status(), &[]);
    super::checks::check_enum::<SecretsBackend>(&SecretsBackend::ALL.map(|v| (v, v.as_str())));
    super::checks::check_enum::<Difficulty>(&Difficulty::ALL.map(|v| (v, v.as_str())));
    super::checks::check_enum::<EstimateTier>(&EstimateTier::ALL.map(|v| (v, v.as_str())));
    super::checks::check_enum::<LimitSafety>(&LimitSafety::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<EtaEstimate>(&eta_estimate(), &[]);
    super::checks::check_enum::<ModelPreset>(&ModelPreset::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<GoalModelOverride>(&goal_model_override(), &[]);
    super::checks::check_enum::<FieldOrigin>(&FieldOrigin::ALL.map(|v| (v, v.as_str())));
    super::checks::check_enum::<SkillSource>(&SkillSource::ALL.map(|v| (v, v.as_str())));
    super::checks::check_enum::<SkillState>(&SkillState::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<PersonalSkill>(&personal_skill(), &[]);
    super::checks::check_struct::<AutocompleteCandidate>(&autocomplete_candidate(), &[]);
    super::checks::check_struct::<CauseExplain>(&cause_explain(), &[]);
    super::checks::check_enum::<AttemptMode>(&AttemptMode::ALL.map(|v| (v, v.as_str())));
    super::checks::check_struct::<Counterexample>(&counterexample(), &[]);
    super::checks::check_struct::<PremiseBroken>(&premise_broken(), &[]);
    super::checks::check_struct::<ArenaScore>(&arena_score(), &[]);
    super::checks::check_struct::<ArenaOutcome>(&arena_outcome(), &[]);
    super::checks::check_union::<UxEventBody>(
        &ux_event_body_all(),
        &[
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &["suites_left_out"],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
        ],
    );
    super::checks::check_enum::<ActionKind>(&ActionKind::ALL.map(|v| (v, v.as_str())));
    super::checks::check_union::<ActionParams>(
        &action_params_all(),
        &[
            &["approval_mode"],
            &["free_text"],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &["base_hash"],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &["base_hash"],
            &[],
            &[],
            &[],
            &["note"],
            &["branch"],
            &[],
            &[],
            &[],
            &["target"],
            &["target"],
            &["target"],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &["approval_mode"],
        ],
    );
    super::checks::check_union::<ActionResult>(
        &action_result_all(),
        &[
            &[],
            &[],
            &[],
            &[],
            &["put_back", "put_back_left_out", "moved_to"],
            &[],
            &[],
            &[],
            &[],
        ],
    );
    super::checks::check_struct::<JunitExpect>(
        &junit_expect(),
        &["tests_min", "failed", "skipped"],
    );
    super::checks::check_struct::<AttachmentIn>(&attachment_in(), &[]);
    super::checks::check_struct::<Notification>(&notification(), &[]);
    super::checks::check_struct::<UxEvent>(&ux_event(), &[]);
    super::checks::check_enum::<MessageKey>(&MessageKey::ALL.map(|v| (v, v.as_str())));
}
