//! Parity of `orch_engine::cards` (card file reading and the per-card checks) with the frozen
//! Python reference (`src/orch/cards.py`).
//!
//! The driver (`tests/parity/cards_driver.py`) builds seeded card files, some cut short or
//! changed as text, and prints the reference's answer for each: the specs, or every refusal
//! with its code, card and Korean message. This test renders the engine's reasons into the
//! same sentences, so the comparison is on the exact text the person sees. For `bad_json`
//! the JSON reader's own detail is compared on its wording and character position; the
//! line and column Python adds are left out.
//!
//! Where the reference crashes (a bare `ValueError` from the run plan on an empty argv
//! entry), the engine must refuse the file with `bad_argv` instead.
//!
//! A missing `python3` or an unimportable reference fails the test with the reason: it never
//! skips.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use orch_engine::cards::{
    self as c, Code, FlagRefusal, IntakeError, PathProblem, Placement, TextProblem, Why,
};
use orch_engine::criteria::Refused;
use orch_engine::model::{CardKind, CardSpec, Effect, Runner, kind_str};
use serde_json::{Value, json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

static REFERENCE: LazyLock<Value> = LazyLock::new(|| {
    let root = repo_root();
    let out = Command::new("python3")
        .arg("-I")
        .arg(root.join("crates/orch-engine/tests/parity/cards_driver.py"))
        .arg(root.join("src"))
        .output()
        .expect("python3 must be on PATH for the parity test");
    assert!(
        out.status.success(),
        "reference driver failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("the driver prints JSON")
});

fn s(v: &Value) -> &str {
    v.as_str().expect("a string")
}

fn arr(v: &Value) -> &Vec<Value> {
    v.as_array().expect("an array")
}

fn strings(v: &Value) -> Vec<String> {
    arr(v).iter().map(|x| s(x).to_owned()).collect()
}

// ---------------------------------------------------------------------------
// The reference's sentences

fn text_ko(p: TextProblem) -> &'static str {
    match p {
        TextProblem::Control => "제어 문자가 있습니다",
        TextProblem::Format => "보이지 않는 서식 문자(방향 제어, 폭 없는 공백 등)가 있습니다",
    }
}

fn path_ko(p: PathProblem) -> &'static str {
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

fn flag_ko(f: &FlagRefusal) -> String {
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

fn refused_ko(r: &Refused) -> String {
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

fn prefix_ko(runner: &str) -> String {
    let allowed: Vec<String> = c::runner_prefixes(runner)
        .expect("a known runner")
        .iter()
        .map(|p| p.join(" "))
        .collect();
    format!(
        "{runner}의 argv는 '{}'로 시작해야 합니다",
        allowed.join(" / ")
    )
}

#[allow(clippy::too_many_lines)]
fn ko(why: &Why) -> String {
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
    }
}

fn placement_ko(p: &Placement) -> String {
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

// ---------------------------------------------------------------------------
// Comparison

fn spec_json(spec: &CardSpec) -> Value {
    json!({
        "slug": spec.slug,
        "kind": kind_str(spec.kind),
        "title": spec.title,
        "instructions": spec.instructions,
        "depends_on": spec.depends_on,
        "owns_paths": spec.owns_paths,
        "acceptance": spec.acceptance.as_ref().map(|a| json!([a.card, a.paths, a.test_ids])),
        "done_criteria": spec.done_criteria.iter().map(|d| json!([
            d.runner, d.argv, [d.expect.tests_min, d.expect.failed, d.expect.skipped]
        ])).collect::<Vec<_>>(),
        "size_planned": spec.size_planned.as_str(),
        "effect_request": spec.effect_request.as_str(),
        "untrusted_inputs": spec.untrusted_inputs,
        "timeout_min": spec.timeout_min,
        "context_files": spec.context_files,
        "milestone": spec.milestone,
        "artifact_out_est_gb": spec.artifact_out_est_gb,
        "input_refs": spec.input_refs,
        "end_to_end": spec.end_to_end,
    })
}

fn error_json(e: &IntakeError) -> Value {
    json!([e.code.as_str(), e.slug, ko(&e.why)])
}

/// The JSON reader's detail, as the engine words it: Python's `line L column C (char N)`
/// is kept as `(char N)`, and the integer-length message is the engine's shorter one.
fn reference_error(v: &Value) -> Value {
    let e = arr(v);
    let mut msg = s(&e[2]).to_owned();
    if s(&e[0]) == "bad_json" {
        static POS: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r": line \d+ column \d+ \(char (\d+)\)$").unwrap());
        msg = POS.replace(&msg, " (char $1)").into_owned();
        if let Some((head, _)) = msg.split_once(": Exceeds the limit (4300 digits)") {
            msg = format!("{head}: integer of more than 4300 digits");
        }
    }
    json!([e[0], e[1], msg])
}

#[test]
fn card_files_match_python() {
    let files = arr(&REFERENCE["files"]);
    let (mut ok, mut refused, mut crashed) = (0, 0, 0);
    for (n, case) in files.iter().enumerate() {
        let text = s(&case["text"]);
        let got = c::parse_cards(text);
        if let Some(crash) = case.get("crash") {
            assert_eq!(
                s(crash),
                "ValueError",
                "case {n}: unexpected reference crash"
            );
            let errs = got.expect_err("the engine refuses what the reference crashes on");
            assert!(
                errs.iter()
                    .any(|e| e.code == Code::Argv
                        && matches!(e.why, Why::Junit(Refused::Invalid(_)))),
                "case {n}: {text:?} -> {errs:?}"
            );
            crashed += 1;
        } else if let Some(specs) = case.get("specs") {
            let got = got.unwrap_or_else(|e| panic!("case {n}: {text:?} refused: {e:?}"));
            let got: Vec<Value> = got.iter().map(spec_json).collect();
            assert_eq!(&Value::Array(got), specs, "case {n}: {text:?}");
            ok += 1;
        } else {
            let want: Vec<Value> = arr(&case["errors"]).iter().map(reference_error).collect();
            let errs = got.expect_err(&format!("case {n}: {text:?} must be refused"));
            let got: Vec<Value> = errs.iter().map(error_json).collect();
            assert_eq!(got, want, "case {n}: {text:?}");
            refused += 1;
        }
    }
    assert!(
        ok > 1000 && refused > 2000 && crashed > 0,
        "{ok} {refused} {crashed}"
    );
}

#[test]
fn refused_flags_match_python() {
    for case in arr(&REFERENCE["flags"]) {
        let argv = strings(&case["argv"]);
        let index = usize::try_from(case["index"].as_u64().expect("index")).expect("index");
        let got = c::refused_flag(s(&case["runner"]), &argv, index).map(|f| flag_ko(&f));
        assert_eq!(got.as_deref(), case["out"].as_str(), "{case}");
    }
}

#[test]
fn path_problems_match_python() {
    for case in arr(&REFERENCE["paths"]) {
        let got = c::path_problem(s(&case["path"])).map(path_ko);
        assert_eq!(got, case["out"].as_str(), "{case}");
    }
}

#[test]
fn placements_match_python() {
    for case in arr(&REFERENCE["placements"]) {
        let mut spec = CardSpec::new("a", CardKind::Build, "t", "i");
        spec.effect_request = Effect::parse(s(&case["effect"])).expect("effect");
        spec.untrusted_inputs = case["untrusted"].as_bool().expect("bool");
        let runners: Vec<Runner> = strings(&case["runners"])
            .iter()
            .map(|r| {
                *Runner::ALL
                    .iter()
                    .find(|x| x.as_str() == r)
                    .expect("runner")
            })
            .collect();
        assert_eq!(c::runner_for(&spec).as_str(), s(&case["need"]), "{case}");
        let got = c::placement_problem(&spec, &runners).map(|p| placement_ko(&p));
        assert_eq!(got.as_deref(), case["out"].as_str(), "{case}");
    }
}

#[test]
fn constants_match_python() {
    let k = &REFERENCE["constants"];
    let mut codes: Vec<&str> = Code::ALL.iter().map(|c| c.as_str()).collect();
    codes.sort_unstable();
    assert_eq!(json!(codes), k["codes"]);
    let prefixes: serde_json::Map<String, Value> = c::RUNNER_PREFIXES
        .iter()
        .map(|(name, p)| ((*name).to_owned(), json!(p)))
        .collect();
    assert_eq!(Value::Object(prefixes), k["prefixes"]);
    let limits = json!([
        c::TIMEOUT_MIN,
        c::TIMEOUT_MAX,
        c::MAX_CARDS,
        c::TITLE_MAX,
        c::INSTRUCTIONS_MAX,
        c::LIST_MAX,
        c::ARGV_MAX,
        c::ARG_MAX_CHARS,
        c::PATH_MAX_CHARS
    ]);
    assert_eq!(limits, k["limits"]);
    let workers: Vec<&str> = c::WORKER_RUNNERS.iter().map(|r| r.as_str()).collect();
    assert_eq!(json!(workers), k["worker_runners"]);
}
