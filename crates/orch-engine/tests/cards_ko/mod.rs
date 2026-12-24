//! The reference's Korean sentences for the engine's reasons (`cards`, `intake`), shared by the
//! card parity tests. Each test uses part of it.
#![allow(dead_code)]

use orch_engine::cards::{self as c, FlagRefusal, PathProblem, Placement, TextProblem, Why};
use orch_engine::criteria::Refused;
use orch_engine::model::{CardKind, kind_str};

pub const NEW_STDLIB_MODULE_KO: &str = "저장소 맨 위나 src/ 바로 아래에 표준 라이브러리와 이름이 같은 모듈(statistics.py, asyncio/ 등)을 \
     새로 만들 수 없습니다. 테스트가 쓰는 표준 라이브러리 모듈을 가립니다. 다른 이름을 쓰세요";

/// `protected.REASON_KO`.
pub const REASON_KO: &[(&str, &str)] = &[
    ("acceptance", "수락 테스트 경로"),
    ("test_config", "테스트 설정 파일"),
    ("snapshot", "스냅샷·녹화 fixture"),
    ("contract_schema", "계약 스키마"),
    ("decision_records", "결정 기록"),
    ("ci_config", "CI·훅 설정"),
    ("git_meta", "git 속성 파일"),
    ("agent_config", "에이전트 설정 파일"),
    ("runner_image", "실행기 이미지 설정"),
    ("orchestrator_control", "오케스트레이터 제어 파일"),
    ("pyproject_test_tables", "pyproject.toml의 테스트 설정"),
    (
        "package_json_test_keys",
        "package.json의 테스트 설정(jest·babel)",
    ),
];

pub fn reason_ko(reason: &str) -> &'static str {
    REASON_KO
        .iter()
        .find(|(k, _)| *k == reason)
        .map(|(_, v)| *v)
        .expect("a known reason")
}

// ---------------------------------------------------------------------------
// The reference's sentences

pub fn text_ko(p: TextProblem) -> &'static str {
    match p {
        TextProblem::Control => "제어 문자가 있습니다",
        TextProblem::Format => "보이지 않는 서식 문자(방향 제어, 폭 없는 공백 등)가 있습니다",
    }
}

pub fn path_ko(p: PathProblem) -> &'static str {
    match p {
        PathProblem::Empty => "경로가 비어 있습니다",
        PathProblem::TooLong => "경로가 너무 깁니다",
        PathProblem::Spaces => "경로 앞뒤에 공백이 있습니다",
        PathProblem::Absolute => "절대 경로는 쓸 수 없습니다",
        PathProblem::BadChar => "경로에 쓸 수 없는 문자가 있습니다",
        PathProblem::Segment => "경로에 빈 칸, '.', '..'은 쓸 수 없습니다",
        PathProblem::Git => "'.git' 경로는 쓸 수 없습니다",
    }
}

pub fn flag_ko(f: &FlagRefusal) -> String {
    match f {
        FlagRefusal::Plugin => "플러그인(-p)은 카드에서 넣을 수 없습니다".to_owned(),
        FlagRefusal::PytestConfig(a) => {
            format!("'{a}'(설정 파일·설정 덮어쓰기)는 카드에서 쓸 수 없습니다")
        }
        FlagRefusal::CombinedShort(a) => {
            format!("'{a}'처럼 묶은 짧은 옵션에 -p, -c, -o를 넣을 수 없습니다")
        }
        FlagRefusal::ConfigOrSnapshot(a) => {
            format!("'{a}'(설정 파일·스냅샷 갱신)는 카드에서 쓸 수 없습니다")
        }
        FlagRefusal::CargoProfile(a) => {
            format!("'{a}'(프로필·불안정 옵션)는 카드에서 쓸 수 없습니다")
        }
        FlagRefusal::ResultPath(a) => format!("'{a}': 결과 파일 경로는 관리 프로그램이 넣습니다"),
        FlagRefusal::Refused(a) => format!("'{a}'는 카드에서 쓸 수 없습니다"),
    }
}

pub fn refused_ko(r: &Refused) -> String {
    match r {
        Refused::EmptyArgv => "done_criteria의 argv가 비어 있습니다".to_owned(),
        Refused::OutputFlag(flag) => format!(
            "카드가 결과 파일 옵션을 직접 적었습니다 ({flag}). 결과 경로는 관리 프로그램이 정합니다"
        ),
        Refused::GoTestWithoutGotestsum => {
            "go test는 JUnit을 쓰지 못합니다. gotestsum -- <go test 인자> 형태로 적어 주세요"
                .to_owned()
        }
        Refused::Nextest => {
            "cargo nextest는 JUnit 경로를 설정 파일로만 받아 P1a에서는 쓸 수 없습니다".to_owned()
        }
        Refused::UnsupportedRunner(runner) => format!("지원하지 않는 테스트 러너입니다: {runner}"),
        Refused::Invalid(_) => panic!("the reference crashes here; no sentence to render"),
    }
}

pub fn prefix_ko(runner: &str) -> String {
    let allowed: Vec<String> = c::runner_prefixes(runner)
        .expect("a known runner")
        .iter()
        // The reference does not read what `cargo test` prints.
        .filter(|p| **p != ["cargo", "test"])
        .map(|p| p.join(" "))
        .collect();
    format!(
        "{runner}의 argv는 '{}'로 시작해야 합니다",
        allowed.join(" / ")
    )
}

#[allow(clippy::too_many_lines)]
pub fn ko(why: &Why) -> String {
    match why {
        Why::BadJson(d) => format!("카드 파일이 올바른 JSON이 아닙니다: {d}"),
        Why::DuplicateKey(k) => {
            // Python's repr of a plain key; the driver's keys have no quote or backslash.
            assert!(!k.contains(['\'', '"', '\\']), "{k:?}");
            format!("같은 항목이 두 번 있습니다: duplicate key '{k}'")
        }
        Why::FileShape => "카드 파일은 배열이나 {\"cards\": [...]}여야 합니다".to_owned(),
        Why::NoCards => "카드가 하나도 없습니다".to_owned(),
        Why::TooManyCards => format!("카드는 한 파일에 {}개까지입니다", c::MAX_CARDS),
        Why::NotAnObject => "카드는 JSON 객체여야 합니다".to_owned(),
        Why::ManagerField(k) => {
            format!("'{k}'는 관리 프로그램이 정합니다. 카드 파일에서 빼 주세요")
        }
        Why::UnknownKey(place, k) => format!("모르는 항목 '{place}{k}'"),
        Why::MissingKey(k) => format!("'{k}' 항목이 필요합니다"),
        Why::NotText(k) => format!("'{k}'는 문자열이어야 합니다"),
        Why::KindEnum => "kind는 build, test, plan, chore 중 하나여야 합니다".to_owned(),
        Why::NotTextList(n) => format!("'{n}'는 문자열 배열이어야 합니다"),
        Why::SizeEnum => {
            "size_planned는 trivial, small, standard, large 중 하나여야 합니다".to_owned()
        }
        Why::EffectEnum => "effect_request는 SE0~SE4 중 하나여야 합니다".to_owned(),
        Why::NotBool(k) => format!("'{k}'는 true 또는 false여야 합니다"),
        Why::Timeout => format!(
            "timeout_min은 {}~{} 사이 정수여야 합니다",
            c::TIMEOUT_MIN,
            c::TIMEOUT_MAX
        ),
        Why::MilestoneType => "'milestone'은 문자열이어야 합니다".to_owned(),
        Why::Number => "artifact_out_est_gb는 0 이상의 수여야 합니다".to_owned(),
        Why::AcceptanceNotObject => "'acceptance'는 객체여야 합니다".to_owned(),
        Why::AcceptanceCardNotText => "'acceptance.card'는 문자열이어야 합니다".to_owned(),
        Why::CriteriaNotArray => "'done_criteria'는 배열이어야 합니다".to_owned(),
        Why::CriterionNotObject => "done_criteria 항목은 객체여야 합니다".to_owned(),
        // Not in the reference: it has no driving proofs.
        Why::ProofNotId => "{\"proof\": …} 항목은 증거 id 하나만 받습니다".to_owned(),
        Why::ProofOnKind(k) => format!("{} 카드는 구동 증거를 부를 수 없습니다", kind_str(*k)),
        Why::UnknownProof(id) => format!("설계안에 없는 구동 증거입니다: {id}"),
        Why::CriterionRunnerNotText => "done_criteria.runner는 문자열이어야 합니다".to_owned(),
        Why::CriterionArgvNotList => {
            "done_criteria.argv는 비지 않은 문자열 배열이어야 합니다(셸 문자열 금지)".to_owned()
        }
        Why::ExpectNotObject => "done_criteria.expect는 객체여야 합니다".to_owned(),
        Why::ExpectNotInt(k) => format!("expect.{k}는 정수여야 합니다"),
        Why::SlugShape => {
            "slug는 영문·숫자로 시작하고 영문·숫자·'.'·'_'·'-'로 64자 이내여야 합니다".to_owned()
        }
        Why::SlugLikeId => {
            "slug가 관리 프로그램 id와 같은 모양입니다. 다른 이름을 쓰세요".to_owned()
        }
        Why::EmptyText(n) => format!("'{n}'가 비어 있습니다"),
        Why::TooLong(n, limit) => format!("'{n}'가 너무 깁니다({limit}자 이내)"),
        Why::BadText(n, p) => format!("'{n}'에 {}", text_ko(*p)),
        Why::Secret(n) => format!("'{n}'에 비밀값으로 보이는 문자열이 있습니다"),
        Why::TooManyItems(n) => format!("'{n}' 항목이 너무 많습니다({}개 이내)", c::LIST_MAX),
        Why::BadPath(n, p, problem) => format!("{n} '{p}': {}", path_ko(*problem)),
        Why::RepeatedPath(n) => format!("'{n}'에 같은 경로가 두 번 있습니다"),
        Why::RepeatedDependency => "depends_on에 같은 카드가 두 번 있습니다".to_owned(),
        Why::DependencyNotText => "depends_on 항목은 비지 않은 문자열이어야 합니다".to_owned(),
        Why::InputRefNotText => "input_refs 항목은 비지 않은 문자열이어야 합니다".to_owned(),
        Why::EndToEndNotTest => "end_to_end는 test 카드에만 쓸 수 있습니다".to_owned(),
        Why::NoOwnsPaths => "owns_paths가 비어 있습니다".to_owned(),
        Why::AcceptanceOnKind(k) => format!("{} 카드에는 acceptance를 쓰지 않습니다", kind_str(*k)),
        Why::TestAcceptanceCard => {
            "test 카드의 acceptance.card는 비워 두거나 자기 slug여야 합니다".to_owned()
        }
        Why::BuildAcceptanceCard => {
            "build 카드의 acceptance.card에는 수락 테스트 카드를 적어야 합니다".to_owned()
        }
        Why::NoAcceptancePaths => "acceptance.paths가 비어 있습니다".to_owned(),
        Why::TestIdNotText => "acceptance.test_ids 항목은 비지 않은 문자열이어야 합니다".to_owned(),
        Why::NoAcceptance => {
            "build 카드에는 수락 테스트 카드(acceptance)가 있어야 합니다".to_owned()
        }
        Why::NoTestIds => "acceptance.test_ids가 비어 있습니다".to_owned(),
        Why::NoCriteria(CardKind::Test) => {
            "test 카드에는 red 확인에 쓸 done_criteria가 있어야 합니다".to_owned()
        }
        Why::NoCriteria(_) => {
            "build 카드에는 기계 판정 기준(done_criteria)이 있어야 합니다".to_owned()
        }
        Why::EndToEndNeedsTests => {
            "종단 수락 카드에는 acceptance.paths와 test_ids가 있어야 합니다".to_owned()
        }
        Why::TooManyCriteria => "done_criteria가 너무 많습니다".to_owned(),
        Why::UnknownRunner(r) => {
            format!("runner '{r}'는 지원하지 않습니다(pytest, vitest, jest, go, cargo)")
        }
        Why::ArgvEmpty => "argv는 비지 않은 문자열 배열이어야 합니다".to_owned(),
        Why::ArgvTooLong => "argv가 너무 길거나 쓸 수 없는 문자가 있습니다".to_owned(),
        Why::Shell => {
            "셸(sh, bash, -c)로 실행할 수 없습니다. 실행 파일과 인자를 배열로 적으세요".to_owned()
        }
        Why::Prefix(r) => prefix_ko(r),
        Why::Flag(f) => flag_ko(f),
        Why::OutsidePath(a) => format!("argv '{a}': 저장소 밖 경로는 쓸 수 없습니다"),
        Why::Junit(r) => refused_ko(r),
        Why::ExpectNegative(n) => format!("expect.{n}은 0 이상의 정수여야 합니다"),
        Why::TestsMinZero => "expect.tests_min은 1 이상이어야 합니다".to_owned(),
        Why::FailedNonzero => "expect.failed는 0이어야 합니다".to_owned(),
        Why::SkippedOnAcceptance => "수락 기준의 expect.skipped는 0이어야 합니다".to_owned(),
        Why::DuplicateSlug => "같은 slug가 파일 안에 두 번 있습니다".to_owned(),
        // Intake.
        Why::GoalClosed(g) => format!("목표 {g}는 이미 끝났거나 취소되어 카드를 받을 수 없습니다"),
        Why::TooManyAtOnce => format!("카드는 한 번에 {}개까지입니다", c::MAX_CARDS),
        Why::SlugTaken => "이 목표에 같은 slug의 카드가 이미 있습니다".to_owned(),
        Why::DependencyMissing(r) => format!("depends_on의 '{r}' 카드를 찾을 수 없습니다"),
        Why::DependencyCancelled(r) => format!("depends_on의 '{r}' 카드는 취소되었습니다"),
        Why::AcceptanceCardMissing(r) => format!("수락 테스트 카드 '{r}'를 찾을 수 없습니다"),
        Why::AcceptanceCardNotTest(r) => format!("'{r}'는 test 카드가 아닙니다"),
        Why::AcceptanceCardCancelled(r) => format!("수락 테스트 카드 '{r}'는 취소되었습니다"),
        Why::AcceptanceCardEndToEnd => {
            "종단 수락 카드는 build 카드 하나의 수락 테스트가 될 수 없습니다".to_owned()
        }
        Why::Cycle(ring) => format!("카드 순서가 돌고 돕니다: {}", ring.join(" → ")),
        Why::TestCardUnused => {
            "이 test 카드를 수락 테스트로 쓰는 build 카드가 없습니다. build 카드와 함께 넣으세요"
                .to_owned()
        }
        Why::OwnPathUnclaimed(shared, own) => format!(
            "test 카드 자신의 acceptance.paths '{shared}'는 build 카드의 수락 테스트 경로 밖이라 \
             테스트가 읽는 데이터·도우미 파일만 둘 수 있습니다(그곳의 테스트 파일은 어느 build \
             카드에도 실리지 않습니다). 이 카드의 acceptance.test_ids({})를 빼고, 테스트는 \
             그것을 돌리는 build 카드의 acceptance.paths 아래에 두고 그 카드의 test_ids에 넣으세요. \
             여러 build 카드에 걸친 테스트는 종단 수락 카드에 두세요",
            own.join(", ")
        ),
        Why::OwnIdOnlyCases(t, cases) => format!(
            "test 카드 자신의 test_ids '{t}'는 그 테스트의 매개변수 경우 전체를 가리키는데, \
             build 카드는 매개변수 id({})만 적었습니다. 이 카드의 \
             test_ids에도 build 카드와 같은 매개변수 id를 적거나, build 카드의 test_ids에 \
             '{t}'를 적으세요",
            cases.join(", ")
        ),
        Why::OwnIdUnclaimed(t) => format!(
            "test 카드 자신의 test_ids '{t}'를 쓰는 build 카드가 없어 이 테스트는 \
             어느 build 카드와도 main에 올라가지 않습니다. 그 build 카드의 \
             acceptance.test_ids에 넣거나, 여러 build 카드에 걸친 테스트는 \
             종단 수락 카드에 두세요"
        ),
        Why::OwnsOverlap(a, b, ga, gb) => format!(
            "'{a}'와 '{b}'가 동시에 돌 수 있는데 owns_paths가 겹칩니다\
             ({ga} / {gb}). depends_on으로 순서를 정하거나 경로를 나누세요"
        ),
        Why::OwnsAcceptance(g, hit) => format!(
            "owns_paths '{g}'가 수락 테스트 경로 '{hit}'와 겹칩니다. 수락 테스트는 \
             보호 파일이라 build·chore 카드는 바꿀 수 없습니다. owns_paths를 그 경로 \
             밖으로 좁히고, 이미 있는 수락 테스트를 함께 고쳐야 하는 일(이름 바꾸기 등)은 \
             plan 카드로 하세요"
        ),
        Why::OnlyTestFiles(g) => format!(
            "owns_paths '{g}'는 테스트 파일만 가리킵니다. build 카드는 테스트 파일을 \
             더하거나 고치거나 지울 수 없으니, 테스트를 바꿔야 하는 일(테스트 추가, \
             이름 바꾸기 등)은 chore 카드로, 새 수락 테스트는 test 카드로 나누세요. \
             이미 있는 수락 테스트를 함께 고쳐야 하면 plan 카드로 하세요"
        ),
        Why::TestNothingToWrite => {
            "이 test 카드가 쓸 수락 테스트 경로가 없습니다(build 카드나 자기 acceptance)".to_owned()
        }
        Why::TestOwnsOutside(g) => {
            format!("test 카드의 owns_paths '{g}'가 수락 테스트 경로 밖입니다")
        }
        Why::AcceptanceOutsideOwns(g) => {
            format!("acceptance.paths '{g}'가 이 카드의 owns_paths 밖입니다")
        }
        Why::OtherAcceptance(owner, g) => {
            format!("다른 카드({owner})의 수락 테스트 경로 '{g}'와 겹칩니다")
        }
        Why::AcceptanceOutsideTestCard(g, card) => {
            format!("수락 테스트 경로 '{g}'가 test 카드 '{card}'의 owns_paths 밖입니다")
        }
        Why::ControlFile(g) => {
            format!("owns_paths '{g}': 오케스트레이터 제어 파일은 카드로 바꿀 수 없습니다")
        }
        Why::ProtectedFile(g, reason) => format!(
            "owns_paths '{g}'는 보호 파일({})입니다. plan 카드만 바꿀 수 있습니다",
            reason_ko(reason)
        ),
        Why::HijackFile(g) => format!(
            "owns_paths '{g}'는 임포트 가로채기 파일(.pth, 바이트코드, 네이티브 모듈, \
             패키지 메타데이터 등)입니다. 다른 이름을 쓰거나 plan 카드로 바꾸세요"
        ),
        Why::RunnerModule(g) => format!(
            "owns_paths '{g}'는 저장소 맨 위나 src/ 바로 아래의 러너·표준 라이브러리 \
             이름 모듈이라 plan 카드가 아니면 만들거나 고칠 수 없고 지우기만 됩니다. \
             새 모듈이면 다른 이름을 쓰고, 지우거나 이름을 바꾸는 일은 plan 카드로 하세요"
        ),
        Why::SharedTestCard(g, other, h) => format!(
            "수락 테스트 경로 '{g}'가 같은 test 카드를 쓰는 build 카드 '{other}'의 \
             '{h}'와 겹칩니다. build 카드마다 수락 테스트 경로를 나누세요"
        ),
        Why::ContextMissing(c) => format!(
            "context_files '{c}'가 기준 트리(main)에 없고, 이 카드나 먼저 끝나는 카드(depends_on)의 \
             owns_paths에도 없습니다. 경로를 고치거나 그 파일을 만드는 카드를 depends_on에 넣으세요"
        ),
        Why::NewStdlib(g) => format!("owns_paths '{g}': {NEW_STDLIB_MODULE_KO}"),
        Why::EndToEndMissing => {
            "목표 전체를 덮는 종단 수락 카드(test, end_to_end: true)가 하나 있어야 합니다"
                .to_owned()
        }
        Why::EndToEndDuplicate(names) => {
            format!("종단 수락 카드가 둘 이상입니다: {}", names.join(", "))
        }
        Why::Se4 => {
            "SE4(배포·공개·결제 등) 카드는 아직 받지 않습니다. 브로커가 생기는 P3부터 됩니다"
                .to_owned()
        }
        Why::Se3 => "SE3(병합·push)는 작업자 카드가 아니라 관리 프로그램이 합니다".to_owned(),
        Why::Placement(p) => placement_ko(p),
        Why::EffectAboveGoal(e) => {
            format!(
                "effect_request {}가 목표의 허가 범위를 넘습니다",
                e.as_str()
            )
        }
    }
}

pub fn placement_ko(p: &Placement) -> String {
    let need = p.need.as_str();
    let what = if p.untrusted_inputs {
        "외부 입력을 읽는 카드(untrusted_inputs)".to_owned()
    } else {
        format!("{} 카드", p.effect.as_str())
    };
    format!(
        "{what}는 {need} 이상 작업자에서만 돌 수 있는데 {need} 작업자 배치는 P1c부터 있습니다(§6.1). \
         지금은 받지 않으니 외부 입력이나 네트워크 없이 할 수 있게 나누세요"
    )
}
