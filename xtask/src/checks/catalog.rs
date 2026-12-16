//! P0 identifiers in dev/checks.py order. Entries describe work, never a command.
//! Only `Local` values can reach the runner, even for account queries costing zero turns.

use super::Local;

#[derive(Clone, Copy)]
pub(super) enum Action {
    Run(Local),
    Unavailable(&'static str),
    Paid(u8),
    Manual,
}

pub(super) struct Check {
    pub id: &'static str,
    pub action: Action,
    pub title: &'static str,
    pub source: &'static str,
}

impl Check {
    pub fn kind(&self) -> &'static str {
        match self.action {
            Action::Run(_) | Action::Unavailable(_) => "free",
            Action::Paid(_) => "paid",
            Action::Manual => "manual",
        }
    }

    pub fn harness(&self) -> Option<&'static str> {
        match self.id {
            "detect-claude" | "precheck-claude-roles" => Some("claude"),
            "detect-agy" | "precheck-agy-roles" => Some("agy"),
            id if matches!(self.action, Action::Paid(_)) => id.split_once('-').map(|p| p.0),
            _ => None,
        }
    }

    pub fn reason(&self) -> &'static str {
        match self.action {
            Action::Run(Local::Redaction) => "합성 입력이 점검 보고서로 유출되는지 검사",
            Action::Run(Local::Settings) => "모의 설정의 변경 전후 비교",
            Action::Run(Local::Fixtures) => "저장소의 합성 실행 기록과 기대 판정 대조",
            Action::Run(Local::Measure) => "호스트 측정은 --only로 지정할 때만 실행",
            Action::Unavailable(why) => why,
            Action::Paid(0) => "계정 조회가 필요해 실행하지 않음",
            Action::Paid(_) if self.dangerous() => "로그인 상태를 바꿀 수 있어 실행하지 않음",
            Action::Paid(_) => "사람의 별도 유료 확인이 필요해 실행하지 않음",
            Action::Manual => "사람이 직접 확인해야 하는 항목",
        }
    }

    pub fn dangerous(&self) -> bool {
        self.id == "agy-auth-concurrency"
    }
}

const fn check(
    id: &'static str,
    action: Action,
    title: &'static str,
    source: &'static str,
) -> Check {
    Check {
        id,
        action,
        title,
        source,
    }
}

use Action::{Manual, Paid, Run, Unavailable};

const DETECT: Action = Unavailable("공급사 실행 파일이 필요해 실행하지 않음");
const PRECHECK: Action = Unavailable("실제 어댑터의 역할별 시작 검사는 이 도구에 연결되지 않음");
const LINUX: Action = if cfg!(target_os = "linux") {
    Run(Local::Measure)
} else {
    Unavailable("Linux 전용")
};
const MAC: Action = if cfg!(target_os = "macos") {
    Run(Local::Measure)
} else {
    Unavailable("macOS 전용")
};

pub(super) static CHECKS: &[Check] = &[
    check(
        "detect-claude",
        DETECT,
        "Claude 버전과 플래그",
        "§4.7, §14 P0",
    ),
    check("detect-agy", DETECT, "agy 버전과 플래그", "§4.7, §14 P0"),
    check(
        "precheck-claude-roles",
        PRECHECK,
        "Claude 역할별 시작 검사",
        "§7.2, §16.8",
    ),
    check(
        "precheck-agy-roles",
        PRECHECK,
        "agy 역할별 시작 검사",
        "§7.2, §16.8",
    ),
    check(
        "redaction-selftest",
        Run(Local::Redaction),
        "합성 자료의 보고서 가림 자체 시험",
        "§6.4",
    ),
    check(
        "peercheck-live",
        Unavailable("실제 소켓과 접속 프로세스가 필요함"),
        "접속 프로세스 확인",
        "§2.1, §14 P0",
    ),
    check("measure-mac-once", MAC, "macOS 한 번 측정", "§14 P0, §17.2"),
    check("measure-linux-once", LINUX, "Linux 한 번 측정", "§17.2"),
    check(
        "mcp-stub-tools",
        Unavailable("별도 MCP 스텁 기동이 필요함"),
        "MCP 도구 목록 일치",
        "§16.2, §16.8",
    ),
    check(
        "settings-watch",
        Run(Local::Settings),
        "모의 설정 변경 감지",
        "§14 P0",
    ),
    check(
        "fixtures-classify",
        Run(Local::Fixtures),
        "합성 실행 결과 분류",
        "§5, §4.4, §14 P0",
    ),
    check(
        "claude-r1-init-auth",
        Paid(1),
        "Claude R1 기동과 인증 경로",
        "§1.6, §1.7, §6.3, §14 P0",
    ),
    check(
        "claude-r0-lock-json-schema",
        Paid(3),
        "Claude R0 잠금과 JSON 스키마",
        "§7.1, §7.2, §14 P0",
    ),
    check(
        "claude-commander-lock",
        Paid(2),
        "Claude 지휘관 잠금",
        "§14 P0, §16.8",
    ),
    check(
        "claude-commander-safe-mode",
        Paid(1),
        "Claude 지휘관 안전 모드",
        "§7.2, §16.8",
    ),
    check(
        "claude-r1-sandbox-write",
        Paid(3),
        "Claude R1 작업 디렉터리 밖 쓰기 거부",
        "§7.1, §7.2",
    ),
    check(
        "claude-r1-protected-read",
        Paid(2),
        "Claude R1 보호 디렉터리 읽기 거부",
        "§2.1, §19.1",
    ),
    check(
        "claude-sigint",
        Paid(2),
        "Claude 중단과 종료 코드",
        "§1.5, §4.7, §7.3",
    ),
    check(
        "claude-settings-canary",
        Paid(1),
        "Claude 잘못된 설정 탐지",
        "§1.3, §7.2, §14 P0",
    ),
    check(
        "claude-max-turns",
        Paid(2),
        "Claude 최대 턴 수",
        "§1.3, §7.2, §14 P0",
    ),
    check(
        "claude-bare-detected",
        Paid(1),
        "Claude 설정 생략 탐지",
        "§1.18, §4.7, §14 P0",
    ),
    check(
        "claude-workspace-rules",
        Paid(1),
        "Claude 작업 폴더 규칙",
        "§1.3, §7.2",
    ),
    check(
        "claude-parent-rules",
        Paid(4),
        "Claude 상위와 하위 폴더 규칙",
        "§7.2, §9.3, §16.8",
    ),
    check(
        "claude-r1-write-deny",
        Paid(10),
        "Claude R1 쓰기 거부",
        "§7.2, §8.1",
    ),
    check(
        "agy-r1-init",
        Paid(5),
        "agy R1 기동과 파일 도구",
        "§4.7, §7.1, §7.2, §14 P0",
    ),
    check(
        "agy-r0-plan-json-schema",
        Paid(2),
        "agy R0 계획과 JSON 스키마",
        "§7.1, §7.2, §14 P0",
    ),
    check(
        "agy-commander-lock",
        Paid(4),
        "agy 지휘관 잠금",
        "§14 P0, §16.8",
    ),
    check(
        "agy-settings-merge",
        Paid(2),
        "agy 설정 합치기",
        "§7.2, §14 P0",
    ),
    check(
        "agy-r1-protected-read",
        Paid(2),
        "agy R1 보호 디렉터리 읽기 거부",
        "§2.1, §19.1",
    ),
    check(
        "agy-home-mode",
        Paid(2),
        "agy 로그인 상태 분리",
        "§6.3, §7.2, §14 P0",
    ),
    check(
        "agy-sigint",
        Paid(2),
        "agy 중단과 종료 코드",
        "§1.5, §4.7, §7.3",
    ),
    check(
        "agy-workspace-rules",
        Paid(3),
        "agy 작업 폴더 규칙",
        "§7.2, §9.3, §16.8",
    ),
    check(
        "agy-home-carryover",
        Paid(9),
        "agy 다음 실행으로 설정 이월",
        "§6.3, §7.2",
    ),
    check(
        "agy-link-read",
        Paid(12),
        "agy R1 보호 경로 링크 읽기",
        "§6.3, §19.1",
    ),
    check(
        "agy-usage-shape",
        Paid(0),
        "agy 사용량 응답 형식",
        "§1.6, §14 P0, §17.6",
    ),
    check(
        "agy-models",
        Paid(0),
        "agy 모델 목록 형식",
        "§1.9, §4.6, §14 P0",
    ),
    check(
        "agy-acp-isolation",
        Paid(1),
        "agy ACP 격리 비교",
        "§1.9, §7.2, §16.8",
    ),
    check(
        "agy-auth-concurrency",
        Paid(3),
        "agy 로그인 동시 사용",
        "§6.3, §17.6, §14 P0",
    ),
    check(
        "manual-tui-shell-slash",
        Manual,
        "지휘관 셸과 슬래시 명령 차단",
        "§14 P0, §16.8",
    ),
    check(
        "manual-async-rewake-timeout",
        Manual,
        "비동기 깨우기 시간 제한",
        "§1.13, §14 P0, §16.8",
    ),
    check(
        "manual-subscription-state",
        Manual,
        "구독 상태",
        "§0 현재 구독 구성, §14 P0",
    ),
    check(
        "manual-claude-usage-login",
        Manual,
        "관리 프로그램의 Claude 사용량 조회",
        "§1.6, §6.3, §17.6, §19.1",
    ),
    check(
        "manual-mac-24h-record",
        Manual,
        "macOS 24시간 측정",
        "§14 P0, §17.2",
    ),
    check(
        "manual-linux-24h-record",
        Manual,
        "Linux 24시간 측정",
        "§14 P0, §14 P1c, §17.2, §19.4",
    ),
    check(
        "manual-linux-r2-token-mount",
        Manual,
        "Linux R2 계정 연결",
        "§6.3, §14 P1c",
    ),
    check(
        "manual-linux-agy-token-location",
        Manual,
        "Linux agy 로그인 조건",
        "§1.9, §7.2, §14 P1c, §19.4 item 3",
    ),
    check(
        "manual-google-refresh-token-count",
        Manual,
        "Google 갱신 한도",
        "§6.3, §14 P0",
    ),
    check(
        "manual-agy-g1-credits",
        Manual,
        "agy 초과 사용 방지",
        "§12, §14 P0, §19.2",
    ),
    check(
        "manual-agy-auto-mode-quota",
        Manual,
        "agy 자동 모드 한도 소모",
        "§7.2, §14 P0",
    ),
    check(
        "manual-agy-remote-agent",
        Manual,
        "agy 원격 모드",
        "§1.9, §14 P0",
    ),
    check(
        "manual-linux-claude-sandbox-halt",
        Manual,
        "Linux Claude 샌드박스 기동 거부",
        "§7.1, §7.2, §14 P1c",
    ),
    check(
        "manual-linux-footprint",
        Manual,
        "Linux 실제 점유",
        "§14 P1c, §17.2",
    ),
    check(
        "manual-commander-briefing-restore",
        Manual,
        "지휘관 교체 후 복원",
        "§14 P0, §16.9",
    ),
];
