//! Project genuine single-turn rows separately from the resident UX protocol.
//! No synthetic decisions or demo counters are added to the installation.
use super::{Board, Goal, Job, Maedeup, Source, mapping::plain, metrics::AgentMemory};
use orch_client::local::{Card, Status};
use orch_contract::{CardState, HoldKind};
use std::collections::{BTreeMap, BTreeSet};

fn reason(c: &Card) -> &'static str {
    match c.hold {
        Some(HoldKind::Blocked) => match c.blocked.as_deref() {
            Some("missing_env") => "실행 환경 부족",
            Some("spec_conflict") => "명세 충돌",
            Some("needs_contract_change") => "계약 변경 필요",
            Some("missing_subtask") => "선행 작업 누락",
            _ => "작업자 요청으로 보류",
        },
        Some(HoldKind::Strikes) => "반복 실패",
        Some(HoldKind::Infra) => "실행 환경 오류",
        Some(HoldKind::OneWay) => "되돌리기 어려운 변경",
        Some(HoldKind::CardProblem) => "카드 조건 확인",
        Some(HoldKind::HumanUndo) => "병합 취소",
        Some(HoldKind::Overlap) => "다른 작업과 범위 중복",
        _ => "보류",
    }
}

fn pressure(s: &str) -> &'static str {
    match s {
        "insufficient memory headroom" => "메모리 여유 부족",
        "critical memory pressure" => "메모리 압력 위험",
        "elevated memory pressure" => "메모리 압력 상승",
        "memory pressure" => "메모리 압력",
        "unknown memory pressure" => "메모리 압력 미확인",
        "stale measurement" => "측정값 만료",
        "no measurement available" => "호스트 측정 불가",
        "high swap-in rate" | "high swap-out rate" | "rapid swap growth" => "스왑 사용 급증",
        "high memory compression" => "메모리 압축 증가",
        "free disk below the floor" => "디스크 여유 부족",
        "CPU busy" => "CPU 포화",
        "process limit near" => "프로세스 한도 근접",
        "waiting for sustained recovery" | "resting after a shed" => "자원 회복 대기",
        "waiting for the previous worker to settle" => "이전 작업자 정리 중",
        "missing measurement after critical pressure" => "메모리 위험 이후 측정 누락",
        _ => "호스트 자원 확인 필요",
    }
}

impl Maedeup {
    /// Atomically replace the board and all measurements, including an empty set.
    pub fn refresh_local(&mut self, status: &Status) {
        use CardState::*;
        let (device, inode) = status.installation;
        let mut board = Board {
            single_turn: true,
            run_id: Some(format!("local-{device}-{inode}")),
            stopped: status.stopped,
            ..Board::default()
        };
        let mut repos = BTreeSet::new();
        let mut goals = BTreeMap::<String, Goal>::new();
        let mut memory = Vec::new();
        let (mut running, mut judging, mut queued) = (0, 0, 0);
        if status.stopped {
            board.blockers.push("전체 멈춤".into());
        }
        if status.paused {
            board.blockers.push("새 작업 일시정지".into());
        }
        if status.stopped_vendors > 0 {
            board
                .blockers
                .push(format!("제공사 {}곳 정지", status.stopped_vendors));
        }
        if status.stopped_offerings > 0 {
            board
                .blockers
                .push(format!("실행 경로 {}개 정지", status.stopped_offerings));
        }
        if let Some(d) = &status.last_denial {
            let mut causes = Vec::new();
            for s in &d.reasons {
                let why = pressure(s);
                if !causes.contains(&why) {
                    causes.push(why);
                }
            }
            if causes.is_empty() {
                causes.push("호스트 자원 확인 필요");
            }
            let age = if d.seconds >= 3600 {
                format!("{}시간", d.seconds / 3600)
            } else if d.seconds < 60 {
                format!("{}초", d.seconds)
            } else {
                format!("{}분", d.seconds / 60)
            };
            board
                .blockers
                .push(format!("{age} 전 보류 · {}", causes.join(" / ")))
        }
        for c in &status.cards {
            repos.insert(c.repo.as_str());
            if c.state == Cancelled {
                continue;
            }
            let goal = goals.entry(c.goal.clone()).or_insert_with(|| Goal {
                title: format!("{} · {}", c.goal, c.repo),
                ..Goal::default()
            });
            goal.total += 1;
            let (stage, action) = match c.state {
                Merged => {
                    goal.merged += 1;
                    board.merged += 1;
                    continue;
                }
                Pinned => continue,
                Waiting => (7, "대기"),
                Ready => (7, "시작 준비"),
                Running => {
                    let step = match c.kind.as_str() {
                        "plan" => 0,
                        "test" => 1,
                        "build" => 2,
                        _ => 7,
                    };
                    (step, "실행 중")
                }
                Checking | RedCheck => (3, "검사 단계"),
                Judging => {
                    judging += 1;
                    (5, "판정 단계")
                }
                Queued => {
                    queued += 1;
                    (6, "병합 대기")
                }
                Merging => {
                    queued += 1;
                    (6, "병합 중")
                }
                Stopped => (7, "정지"),
                WaitingEnv => (7, "환경 대기"),
                Held => (7, reason(c)),
                _ => (7, "단계 미상"),
            };
            let issue = matches!(c.state, Held | WaitingEnv | Stopped);
            if issue {
                board.blockers.push(format!("{} · {action}", c.id))
            }
            let mut agent = "—";
            let mut detail = action.to_owned();
            if c.state == Running {
                if let Some(w) = &c.worker {
                    if w.bytes.is_some() {
                        running += 1;
                        agent = "X";
                        detail = format!("실행 중 · {}초", w.seconds);
                    } else {
                        detail = "실행 기록 · 연결 미확인".into();
                    }
                    memory.push(AgentMemory {
                        label: format!("{agent}·{}·{}", c.id, w.attempt),
                        bytes: w.bytes,
                    });
                } else {
                    detail = "실행 기록 · 연결 미확인".into();
                }
            } else if c.state == Held && action != "보류" {
                detail = format!("보류 · {action}");
            }
            board.jobs.push(Job {
                id: c.id.clone(),
                title: plain(&c.title),
                agent: agent.into(),
                stage,
                issue,
                detail,
            });
        }
        board.unconfirmed = status
            .cards
            .iter()
            .filter(|c| c.state == Running && c.worker.as_ref().is_none_or(|w| w.bytes.is_none()))
            .count();
        board.running = Some(running);
        board.queue = Some((judging, queued));
        board.project = match repos.len() {
            0 => "로컬".into(),
            1 => repos.first().unwrap().to_string(),
            n => format!("저장소 {n}개"),
        };
        board.status = if status.stopped {
            "멈춤"
        } else if status.paused {
            "일시정지"
        } else if memory.iter().any(|m| m.bytes.is_some()) {
            "실행 중"
        } else if board.unconfirmed > 0 {
            "연결 확인"
        } else {
            "대기"
        }
        .into();
        board.goals = goals.into_values().collect();
        board.jobs.sort_by_key(|job| (!job.issue, job.agent == "—"));
        self.connection_notice = None;
        self.source = Source::Snapshot;
        self.simulated_source = false;
        self.set_local_memory(memory);
        self.replace_board(board);
    }
}
