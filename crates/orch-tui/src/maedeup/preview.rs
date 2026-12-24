//! Deterministic sample data for the local design walkthrough only.
use super::{Board, Decision, Goal, Job, Maedeup, Page, Resource};

pub(super) fn sample() -> Board {
    Board {
        project: "teamcal".into(),
        status: "정상".into(),
        merged: 7,
        goals: [("G7  팀 캘린더",5,7),("G8  로그인 세션",4,6),("G9  공휴일",2,4)]
        .map(|(title,merged,total)| Goal{title:title.into(),merged,total,..Goal::default()}).into(),
        jobs: [
            (
                "C0043",
                "X1",
                "알림 스케줄러",
                3,
                true,
                "재시도 2/3 · 실패 2건",
            ),
            ("C0052", "G2", "세션 갱신 원인", 2, false, "전체 다시 보기"),
            (
                "C0040",
                "G2",
                "반복 일정 저장 모델",
                6,
                false,
                "재검사 115/132",
            ),
            (
                "C0042",
                "C1",
                "일정 목록 페이지",
                5,
                false,
                "판정 중 · 교차 검토",
            ),
            (
                "C0044",
                "G1",
                "주간 뷰 반복 표시",
                4,
                false,
                "구동 증거 2/4",
            ),
            (
                "C0046",
                "C2",
                "반복 일정 편집 API",
                3,
                false,
                "검사 18개 통과",
            ),
            (
                "C0041",
                "C1",
                "반복 규칙 파서",
                2,
                false,
                "구현 중 · rrule.ts",
            ),
        ]
        .map(|(id, agent, title, stage, issue, detail)| Job {
            id: id.into(),
            memory_key: None,
            agent: agent.into(),
            title: title.into(),
            stage,
            issue,
            detail: detail.into(),
        })
        .into(),
        decisions: vec![
            Decision {
                subject:"C0045".into(), title:"DB 마이그레이션 병합 허락".into(), age:"18분".into(),
                risk:"되돌리기 어려움 · 막힌 카드 2장".into(),
                detail:"C0045 · 기존 일정 1,284건에 반복 규칙을 추가합니다.".into(),
                fields:vec![
                    ("변경 내용","events에 rrule, exdates 열을 추가하고 기존 일정을 변환합니다.".into()),
                    ("위험","되돌릴 때 새 반복 정보가 사라집니다. 이전 버전은 반복 일정을 한 번만 표시합니다.".into()),
                    ("복구 방법","변환 전 스냅숏을 복원하고 역방향 마이그레이션으로 추가한 두 열을 제거합니다.".into()),
                    ("검사 · 판정","7종 통과 · Gemini 판정 통과".into()),
                    ("변경 경로","migrations/0045_events_rrule.sql".into()),
                    ("승인 후","C0049와 C0050이 시작됩니다.".into()),
                ],
                diff:Some("+ ALTER TABLE events ADD COLUMN rrule TEXT;\n+ ALTER TABLE events ADD COLUMN exdates DATE[];\n+ UPDATE events SET rrule = …  (1,284행 변환)"),
                preview_merge:true,..Decision::default()
            },
            Decision {
                subject:"시간대".into(), title:"시간대 변환 재계획 검토".into(),age:"26분".into(),
                risk:"검사 3회 실패 · 재계획 필요".into(),
                detail:"일광 절약 시간 경계의 실패 사례를 먼저 해결합니다.".into(),
                fields:vec![
                    ("변경 내용","시간대 변환보다 경계 시각 테스트를 먼저 작성합니다.".into()),
                    ("위험","전환 시각에 일정이 한 시간씩 어긋날 수 있습니다.".into()),
                    ("복구 방법","직전 작업 계획을 다시 선택합니다.".into()),
                    ("승인 후","기존 계획을 새 검사 순서로 바꿉니다.".into()),
                ],..Decision::default()
            },
            Decision {
                subject:"ical-generator".into(), title:"패키지 추가 검토".into(),age:"3분".into(),
                risk:"새 의존성 · 기능 중복".into(),
                detail:"ical-generator ^8.0을 일정 내보내기에 사용합니다.".into(),
                fields:vec![
                    ("위험","기존 rrule과 반복 규칙 처리 기능이 겹칩니다.".into()),
                    ("적용 범위","반복 규칙은 기존 구현을 유지하고 내보내기 기능만 추가합니다.".into()),
                    ("복구 방법","패키지 목록과 잠금 파일을 이전 버전으로 복원합니다.".into()),
                ],diff:Some("+ ical-generator  ^8.0"),..Decision::default()
            },
        ],
        resources: [
            ("C1", 2.5, "Claude · 일정 목록과 파서"),
            ("C2", 2.3, "Claude · 반복 일정 편집 API"),
            ("X1", 2.1, "Codex · 알림 스케줄러"),
            ("G1", 1.9, "Gemini · 주간 뷰"),
            ("G2", 1.6, "Gemini · 세션과 일정 모델"),
        ]
        .map(|(name, gib, note)| Resource {
            name: name.into(),
            used_gib: Some(gib),
            note: note.into(),
            ..Resource::default()
        })
        .into(),
        blockers: vec![
            "결정 대기 18분 · C0045가 C0049와 C0050을 막고 있어요".into(),
            "메모리 예시 · 0.1 GiB 부족 · 여유 5.6 − 예약 3.2 − 새 작업자 2.0 < 예비 0.5".into(),
            "판정 2건 대기 · 판정 자리 1개 사용 중".into(),
        ],
        ..Board::default()
    }
}

impl Maedeup {
    pub(super) fn resolve_preview(&mut self) {
        let i = self.selected;
        let board = &mut self.board;
        let decision = board.decisions.remove(i);
        if decision.preview_merge {
            board.blockers.remove(0);
            board.merged += 1;
            self.celebration = Some(self.tick);
            if let Some(goal) = board.goals.iter_mut().find(|g| g.title.starts_with("G7 ")) {
                goal.merged += 1;
            }
            for (id, agent, title, stage, detail) in [
                ("C0049", "C1", "종단 수락 테스트", 2, "구현 중"),
                ("C0050", "X1", "회귀 테스트", 3, "검사 중"),
            ] {
                board.jobs.push(Job {
                    id: id.into(),
                    memory_key: None,
                    agent: agent.into(),
                    title: title.into(),
                    stage,
                    detail: detail.into(),
                    issue: false,
                });
            }
        }
        self.select(i);
        self.job_offset = 0;
        self.page = Page::Home;
    }
}
