//! Read-only projection of the current contract snapshot. No display string is an action.
use super::{Board, Decision, Job, Resource};
use orch_contract::{
    ActivityVerb, CardKind, CardRow, CardState, EngineState, Level, Scalar, Snapshot, TodoItem,
    TodoKind,
};

// §27.2: sanitize again at the screen boundary, including identifiers and model fields.
fn plain(value: &str) -> String {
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

fn decision(item: &TodoItem, now: f64) -> Decision {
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
    let seconds = (now - item.created_at).max(0.) as u64;
    let age = if seconds < 60 {
        format!("{seconds}초")
    } else {
        format!("{}분", seconds / 60)
    };
    Decision {
        title,
        detail,
        age,
        preview_merge: false,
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
    let agent = match card.model.as_ref().map(|m| m.harness.as_str()) {
        Some("claude") => "C",
        Some("codex") => "X",
        Some("agy") => "G",
        _ => "—",
    };
    Some(Job {
        id: plain(&card.card_id),
        title: plain(&card.title.text),
        agent: agent.into(),
        stage,
        issue: matches!(card.state, Held | WaitingEnv | Stopped)
            || verb == Some(ActivityVerb::WaitingLimit),
        detail: card
            .elapsed_s
            .map_or_else(|| action.into(), |s| format!("{action} · {s}초")),
    })
}

pub(super) fn project(snapshot: &Snapshot) -> Board {
    let stopped = matches!(
        snapshot.engine.state,
        EngineState::Paused | EngineState::Stopped | EngineState::Offline
    ) || snapshot.engine.stops.iter().any(|stop| stop.scope == "all");
    let status = match snapshot.engine.state {
        EngineState::Running if stopped => "전체 정지",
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
        project: plain(
            snapshot
                .goals
                .first()
                .map_or(&snapshot.run_id, |g| &g.repo_id),
        ),
        status: status.into(),
        stopped,
        merged: snapshot.counters.merged_today,
        goals: snapshot
            .goals
            .iter()
            .map(|g| {
                format!(
                    "{} {} {}/{}",
                    plain(&g.goal_id),
                    plain(&g.title.text),
                    g.cards_merged,
                    g.cards_total
                )
            })
            .collect(),
        decisions: todos
            .into_iter()
            .map(|item| decision(item, snapshot.at))
            .collect(),
        jobs: snapshot.cards.iter().filter_map(job).collect(),
        ..Board::default()
    };
    board.jobs.sort_by_key(|j| !j.issue);
    if stopped {
        board.blockers.push(status.into());
    }
    if let Some(item) = board.decisions.first() {
        board.blockers.push(format!(
            "결정 대기 {}건 · {} · {}",
            board.decisions.len(),
            item.title,
            item.age
        ));
    }
    for p in &snapshot.places {
        let name = plain(&p.place);
        if let Some(reason) = &p.blocked_reason {
            board
                .blockers
                .push(format!("{name} · {}", plain(reason.key.as_str())));
        }
        let mut note = p
            .free_gib
            .filter(|g| g.is_finite() && *g >= 0.)
            .map_or_else(|| "여유 미상".into(), |g| format!("여유 {g:.1} GiB"));
        if let Some(pressure) = &p.pressure {
            note.push_str(&format!(" · {}", plain(pressure)))
        }
        // Place memory is free host capacity, never per-agent RSS.
        board.resources.push(Resource {
            name,
            used_gib: None,
            note,
        });
    }
    for j in board.jobs.iter().filter(|j| j.issue) {
        board.blockers.push(format!("{} · {}", j.id, j.detail));
    }
    board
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
    }

    #[test]
    fn scoped_stop_does_not_stop_other_cards_or_accept_control_text() {
        let mock = MockEngine::load("home_stopped").unwrap();
        let mut snap = mock.state().clone();
        snap.cards[0].title.text = "표시\x1b\u{9b}\r\n\u{202e}\u{200f}\u{e0001}문자".into();
        let board = project(&snap);
        assert!(!board.stopped);
        assert!(board.jobs.iter().any(|row| row.title == "표시문자"));
        assert!(board.jobs.iter().any(|row| row.issue));
        snap.engine.stops[0].scope = "all".into();
        assert!(project(&snap).stopped);
    }
}
