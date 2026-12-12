//! Deterministic sample data for the local design walkthrough only.
use super::{Board, Decision, Job, Maedeup, Page, Resource};

pub(super) fn sample() -> Board {
    Board {
        project: "teamcal".into(),
        status: "정상".into(),
        merged: 7,
        goals: [
            "G7  팀 캘린더     5/7",
            "G8  로그인 세션   4/6",
            "G9  공휴일        2/4",
        ]
        .map(String::from)
        .into(),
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
                "병합 중 · 재검사 115/132",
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
            agent: agent.into(),
            title: title.into(),
            stage,
            issue,
            detail: detail.into(),
        })
        .into(),
        decisions: [
            (
                "DB 마이그레이션 병합 허락",
                "18분",
                true,
                concat!(
                    "C0045 · 기존 일정 1,284건에 반복 규칙을 추가합니다. ",
                    "검사 7종과 교차 판정을 통과했어요. 되돌릴 때 새 반복 정보가 사라집니다. ",
                    "승인하면 C0049와 C0050이 시작됩니다."
                ),
            ),
            (
                "시간대 변환 재계획 검토",
                "26분",
                false,
                concat!(
                    "시간대 변환 검사가 세 번 실패했습니다. ",
                    "일광 절약 시간 경계의 실패 사례를 먼저 고치는 계획으로 바꿉니다."
                ),
            ),
            (
                "패키지 추가 검토",
                "3분",
                false,
                concat!(
                    "ical-generator와 기존 rrule의 역할이 겹칩니다. ",
                    "기존 반복 규칙 처리를 유지하고 내보내기용 패키지만 추가합니다."
                ),
            ),
        ]
        .map(|(title, age, preview_merge, detail)| Decision {
            preview_merge,
            title: title.into(),
            age: age.into(),
            detail: detail.into(),
        })
        .into(),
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
        })
        .into(),
        blockers: vec![
            "결정 대기 18분 · C0045가 C0049와 C0050을 막고 있어요".into(),
            "메모리 0.1 GiB 부족 · 여유 5.6 − 예약 3.2 − 새 작업자 2.0 < 예비 0.5".into(),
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
            board.goals[0] = "G7  팀 캘린더     6/7".into();
            for (id, agent, title, stage, detail) in [
                ("C0049", "C1", "종단 수락 테스트", 2, "구현 중"),
                ("C0050", "X1", "회귀 테스트", 3, "검사 중"),
            ] {
                board.jobs.push(Job {
                    id: id.into(),
                    agent: agent.into(),
                    title: title.into(),
                    stage,
                    detail: detail.into(),
                    issue: false,
                });
            }
        }
        self.selected = i.min(board.decisions.len().saturating_sub(1));
        self.job_offset = 0;
        self.page = Page::Home;
    }
}
