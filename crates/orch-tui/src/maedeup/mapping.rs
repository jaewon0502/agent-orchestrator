//! Read-only projection of the current contract snapshot. No display string is an action.
use super::{Board, Decision, Goal, Job, Resource, metrics};
use orch_contract::{
    ActivityVerb, CardKind, CardRow, CardState, EngineState, Level, MessageKey, Scalar, Snapshot,
    TodoItem, TodoKind, ids::Kind,
};
use std::collections::{HashMap, HashSet};

// §27.2: sanitize again at the screen boundary, including identifiers and model fields.
pub(super) fn plain(value: &str) -> String {
    value
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'
            | '\u{e0000}'..='\u{e007f}')
        })
        .collect()
}

fn notice(key: &str) -> String {
    match key {
        "one_way.db_migration.why" => {
            "데이터를 변환하면 이전 구조로 복귀할 때 값이 유실될 수 있습니다."
        }
        "one_way.db_migration.undo" => "역방향 마이그레이션과 백업 복원 가능 여부를 확인하세요.",
        "one_way.public_api.why" => "기존 호출자가 이전 규격에 의존할 수 있습니다.",
        "one_way.public_api.undo" => "이전 API와 호환되는 경로를 확인하세요.",
        "one_way.dependency_major.why" => {
            "주 버전이 달라지면 기존 코드와 호환되지 않을 수 있습니다."
        }
        "one_way.dependency_major.undo" => "이전 버전과 잠금 파일로 복구 가능한지 확인하세요.",
        "one_way.data_format.why" => "기존 데이터의 형식이 달라집니다.",
        "one_way.data_format.undo" => "기존 형식으로 역변환할 수 있는지 확인하세요.",
        "one_way.auth_permission.why" => "인증 절차나 접근 권한이 변경됩니다.",
        "one_way.auth_permission.undo" => "변경 전 권한 설정과 복구 절차를 확인하세요.",
        "one_way.destructive_data.why" => "삭제한 데이터를 복구하지 못할 수 있습니다.",
        "one_way.destructive_data.undo" => "백업과 복원 절차를 확인하세요.",
        "one_way.license.why" => "배포 조건이 변경될 수 있습니다.",
        "one_way.license.undo" => "기존 라이선스와 배포 기록을 확인하세요.",
        "one_way.ci_release.why" => "빌드 및 배포 경로가 변경됩니다.",
        "one_way.ci_release.undo" => "직전 배포 설정으로 되돌릴 수 있는지 확인하세요.",
        other => other,
    }
    .into()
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

fn decision(item: &TodoItem, snapshot: &Snapshot) -> Decision {
    use TodoKind::*;
    let kind = match item.kind {
        ResumeAll => "전체 정지 해제",
        ResumePause => "일시정지 해제",
        ResumeScope => "범위 정지 해제",
        Unhold => "보류 검토",
        PackageRequest => "패키지 요청",
        OneWayReview => "되돌리기 어려운 변경 검토",
        ProofFailed => "구동 증거 실패",
        HillclimbDecision => "실험 예산 결정",
        Phase0Waiting => "초기 설계 확인",
        PrepFailed => "준비 실패",
        PlanFailed => "계획 실패",
        Se4Approval | Se4Unknown => "외부 실행 확인",
        CredentialMissing | TokenAge | AgyLogin | OfferingToken => "계정 연결 확인",
        NoCrossVerifier => "교차 판정자 없음",
        BaselineBlocked => "기준 검사 막힘",
        CliStopped => "CLI 중단",
        ControlApply => "설정 변경 확인",
        DecisionConfirm => "결정 확인",
        ArenaResult => "두 안 비교",
        LandingPending => "반영 대기",
        _ => item.title.key.as_str(),
    };
    let mut title = plain(kind);
    if let Some(text) = item.title.text_args.get("lineage") {
        title.push_str(&format!(" · {}", plain(&text.text)));
    } else if let Some(Scalar::Str(name)) = item.title.args.get("name") {
        title.push_str(&format!(" · {}", plain(name)));
    }
    let id = item
        .target
        .as_ref()
        .map_or(&item.item_id, |target| &target.id);
    let mut detail = plain(id);
    if let Some(text) = &item.detail {
        detail.push_str(&format!(" · {}", plain(&text.text)));
    }
    let mut fields = vec![];
    for flag in &item.one_way {
        fields.push((
            "변경 경로",
            flag.paths
                .iter()
                .map(|v| plain(v))
                .collect::<Vec<_>>()
                .join(" · "),
        ));
        fields.push(("위험", notice(flag.why.key.as_str())));
        fields.push(("복구 확인", notice(flag.undo.key.as_str())));
        if let Some(note) = &flag.judge_note {
            fields.push(("판정 의견", plain(&note.text)));
        }
    }
    if let Some(package) = &item.package {
        fields.push((
            "요청",
            format!(
                "{} · {} {}",
                plain(&package.card_id),
                plain(&package.name),
                plain(package.version_spec.as_deref().unwrap_or(""))
            ),
        ));
        fields.push(("요청 이유", plain(&package.reason.text)));
    }
    if let Some(card) =
        affected_card(item).and_then(|id| snapshot.cards.iter().find(|card| card.card_id == id))
    {
        fields.push((
            "관련 카드",
            format!("{} · {}", plain(&card.goal_id), plain(&card.title.text)),
        ));
        if let Some(hold) = &card.hold {
            use orch_contract::HoldKind::*;
            let why = match hold.hold_kind {
                Strikes => format!("실패 {}회", hold.strikes),
                Blocked => "작업자가 진행할 수 없는 상태를 보고했습니다.".into(),
                Overlap => "이전 보류 작업과 범위가 겹칩니다.".into(),
                OneWay => "되돌리기 어려운 변경입니다.".into(),
                HumanUndo => "병합이 취소되었습니다.".into(),
                Infra => "실행 환경에 문제가 있습니다.".into(),
                _ => "카드 상태를 확인하세요.".into(),
            };
            fields.push(("보류 원인", why));
        }
    }
    let seconds = (snapshot.at - item.created_at).max(0.) as u64;
    let age = if seconds < 60 {
        format!("{seconds}초")
    } else {
        format!("{}분", seconds / 60)
    };
    Decision {
        identity: Some((item.item_id.clone(), item.version)),
        subject: plain(affected_card(item).unwrap_or(id)),
        title,
        detail,
        age,
        risk: if !item.one_way.is_empty() {
            "되돌리기 어려움"
        } else {
            match item.level {
                Level::High => "우선 검토",
                Level::Warn => "주의",
                _ => "확인 필요",
            }
        }
        .into(),
        fields,
        ..Decision::default()
    }
}

fn job(card: &CardRow) -> Option<Job> {
    use CardState::*;
    let verb = card.activity.as_ref().map(|a| a.verb);
    // Sentinel 7 suppresses the timeline when the current phase is unknown.
    let (stage, action) = match card.state {
        Merged | Pinned | Cancelled => return None,
        Waiting => (7, "대기"),
        Ready => (7, "준비됨"),
        WaitingEnv => (7, "환경 대기"),
        Stopped => (7, "정지"),
        Held => (7, "보류"),
        Running => {
            let phase = match card.kind {
                CardKind::Plan => 0,
                CardKind::Test => 1,
                CardKind::Build => 2,
                _ => 7,
            };
            let activity = match verb {
                Some(ActivityVerb::Editing) => "고치기",
                Some(ActivityVerb::Reading) => "읽기",
                Some(ActivityVerb::Testing) => "테스트",
                Some(ActivityVerb::WaitingLimit) => "한도 대기",
                Some(ActivityVerb::Retrying) => "재시도",
                Some(ActivityVerb::PremiseReview) => "전제 재점검",
                Some(ActivityVerb::Thinking) => "생각 정리",
                _ => "실행 중",
            };
            (phase, activity)
        }
        Checking if verb == Some(ActivityVerb::Proving) => (4, "구동 증거"),
        RedCheck | Checking => (3, "검사 중"),
        Judging => (5, "판정 중"),
        Queued => (6, "병합 대기"),
        Merging => (6, "병합 중"),
        _ => (7, "단계 미상"),
    };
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
    Some(Job {
        id: plain(&card.card_id),
        memory_key,
        title: plain(&card.title.text),
        agent: agent.into(),
        stage,
        issue: matches!(card.state, Held | WaitingEnv | Stopped)
            || (card.state == Running && verb == Some(ActivityVerb::WaitingLimit)),
        detail: card
            .elapsed_s
            .map_or_else(|| action.into(), |s| format!("{action} · {s}초")),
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
fn group_blockers(board: &mut Board, todos: &[&TodoItem], cards: &[CardRow]) {
    let mut by_card = HashMap::new();
    let mut explained = HashSet::new();
    let blockers = &mut board.blockers;
    if board.stopped {
        blockers.push(format!("엔진 {}", board.status));
    }
    for (i, (item, decision)) in todos.iter().zip(&board.decisions).enumerate() {
        let action = match item.kind {
            TodoKind::Unhold => "보류 해제 검토",
            TodoKind::ResumeScope => "정지 해제 검토",
            _ => &decision.title,
        };
        let reason = format!("{action} · {} · 결정 {}번", decision.age, i + 1);
        if board.stopped && matches!(item.kind, TodoKind::ResumeAll | TodoKind::ResumePause) {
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
        } else if let Some(target) = &item.target {
            blockers.push(format!("{} · {reason}", plain(&target.id)));
        } else {
            blockers.push(reason);
        }
    }
    for card in cards {
        let Some(row) = job(card) else { continue };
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
        }
        board.jobs.push(row);
    }
    board.jobs.sort_by_key(|j| !j.issue);
}

fn place_blocked(key: MessageKey) -> &'static str {
    match key {
        MessageKey::PlaceBlockedMemory => "메모리 부족",
        MessageKey::PlaceBlockedCpu => "CPU 여유 부족",
        MessageKey::PlaceBlockedDisk => "디스크 여유 부족",
        MessageKey::PlaceBlockedLimit => "사용 한도 대기",
        MessageKey::PlaceBlockedLoginHome => "로그인 환경 확인 필요",
        MessageKey::PlaceBlockedSsh => "SSH 연결 확인 필요",
        MessageKey::PlaceBlockedStaleSample => "자원 측정값 갱신 필요",
        MessageKey::PlaceBlockedMergeQueue => "병합 대기열 확인 필요",
        other => other.as_str(),
    }
}

pub(super) fn project(snapshot: &Snapshot) -> Board {
    let all_stopped = snapshot.engine.stops.iter().any(|stop| stop.scope == "all");
    let stopped = matches!(
        snapshot.engine.state,
        EngineState::Paused | EngineState::Stopped | EngineState::Offline
    ) || all_stopped;
    let status = match snapshot.engine.state {
        EngineState::Running | EngineState::Paused if all_stopped => "전체 정지",
        EngineState::Running => "실행 중",
        EngineState::Paused => "일시정지",
        EngineState::Starting => "시작 중",
        EngineState::Stopped => "정지",
        EngineState::Degraded => "성능 저하",
        EngineState::Offline => "연결 끊김",
        _ => "상태 미상",
    };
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
    let mut board = Board {
        run_id: Some(snapshot.run_id.clone()),
        project: plain(
            snapshot
                .goals
                .first()
                .map_or(&snapshot.run_id, |g| &g.repo_id),
        ),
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
        goals: snapshot
            .goals
            .iter()
            .map(|g| Goal {
                title: format!("{}  {}", plain(&g.goal_id), plain(&g.title.text)),
                merged: g.cards_merged,
                total: g.cards_total,
            })
            .collect(),
        decisions: todos.iter().map(|item| decision(item, snapshot)).collect(),
        ..Board::default()
    };
    group_blockers(&mut board, &todos, &snapshot.cards);
    place_constraints(&mut board, snapshot);
    board
}

fn place_constraints(board: &mut Board, snapshot: &Snapshot) {
    // Surface admission failures even when there are also pending decisions.
    // An engine-wide stop retains the first row. Host capacity and worker
    // usage are independent; a large process alone is not a blocker.
    let mut seen = HashSet::new();
    let mut places = Vec::new();
    let mut resources: HashMap<&str, usize> = HashMap::new();
    let mut rows: Vec<_> = snapshot.places.iter().collect();
    rows.sort_by_key(|p| p.blocked_reason.is_none());
    for p in rows {
        let name = plain(&p.place);
        let blocked = p.blocked_reason.as_ref().map(|r| r.key);
        if let Some(key) = blocked
            && seen.insert((p.place.as_str(), key))
        {
            places.push(format!("{name} · {}", place_blocked(key)));
        }
        let note = if blocked == Some(MessageKey::PlaceBlockedStaleSample) {
            "측정 만료 · 여유 미상".into()
        } else {
            host_memory(p.free_gib, p.pressure.as_deref())
        };
        if let Some(&index) = resources.get(p.place.as_str()) {
            let previous = &mut board.resources[index];
            if previous.note != note {
                previous.note = "여유 미상 · 측정값 불일치".into();
            }
        } else {
            resources.insert(&p.place, board.resources.len());
            board.resources.push(Resource {
                name,
                used_gib: None,
                note,
            });
        }
    }
    let first = usize::from(board.stopped);
    board.blockers.splice(first..first, places);
}

fn host_memory(free_gib: Option<f64>, pressure: Option<&str>) -> String {
    let mut note = match free_gib.filter(|g| g.is_finite() && *g >= 0.) {
        Some(g) if g > 0. && g < 0.1 => format!("여유 {:.1} MiB", g * 1024.),
        Some(g) => format!("여유 {g:.1} GiB"),
        None => "여유 미상".into(),
    };
    if let Some(level) = pressure {
        let level = match level {
            "normal" => "정상",
            "warning" | "warn" => "주의",
            "critical" => "위험",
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
    fn snapshot_preserves_decisions_and_proof_without_guessing_rss() {
        let mock = MockEngine::load("home_running").unwrap();
        let board = project(mock.state());
        assert_eq!(board.decisions.len(), mock.state().todo.decide_now.len());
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
        assert!(board.blockers[2].contains("패키지 요청"));
        assert!(board.blockers[2].contains("환경 대기"));
        assert!(
            board.decisions[2]
                .fields
                .iter()
                .any(|(label, _)| *label == "관련 카드")
        );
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
        snap.places[0].blocked_reason = Some(reason);
        let board = project(&snap);
        // One unbound request, three issue cards and a host constraint.
        assert_eq!(board.blockers.len(), 5);
        assert!(board.blockers.iter().any(|row| row == "C00014 · 보류"));
        assert!(
            board
                .blockers
                .iter()
                .any(|row| row == "local · 메모리 부족")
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
    fn global_stop_and_its_resume_request_are_one_engine_problem() {
        let mock = MockEngine::load("confirm_modal_human_only").unwrap();
        let board = project(mock.state());
        assert!(board.stopped);
        assert_eq!(board.blockers.len(), 1);
        assert!(board.blockers[0].contains("전체 정지 해제"));
    }
}
