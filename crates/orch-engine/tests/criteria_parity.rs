//! Parity of `orch_engine::criteria` with the frozen Python reference
//! (`src/orch/checks/criteria.py`).
//!
//! The driver (`tests/parity/criteria_driver.py`) builds seeded cases and prints each with the
//! reference's answer: JUnit flag injection, test id matching, the pass rule, the red check,
//! the baseline comparison and the flaky decision. The engine returns reason values (R5); this
//! test renders them into the reference's Korean sentences, five ids and "외 N개" included,
//! and compares the text.
//!
//! A missing `python3` or an unimportable reference fails the test with the reason: it never
//! skips.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use orch_engine::criteria::{self as cr, DoneCriterion, Expect, FlakyDecision, Reason, Refused};
use orch_engine::junit::{CaseResult, CaseStatus, JunitReport};
use serde_json::{Value, json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

static REFERENCE: LazyLock<Value> = LazyLock::new(|| {
    let root = repo_root();
    let out = Command::new("python3")
        .arg("-I")
        .arg(root.join("crates/orch-engine/tests/parity/criteria_driver.py"))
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

fn cases(key: &str) -> &'static [Value] {
    REFERENCE[key].as_array().expect("cases")
}

fn s(v: &Value) -> &str {
    v.as_str().expect("string")
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .expect("list")
        .iter()
        .map(|x| s(x).to_owned())
        .collect()
}

fn status(name: &str) -> CaseStatus {
    match name {
        "passed" => CaseStatus::Passed,
        "failed" => CaseStatus::Failed,
        "error" => CaseStatus::Error,
        "skipped" => CaseStatus::Skipped,
        other => panic!("unknown status {other}"),
    }
}

fn report(v: &Value) -> Option<JunitReport> {
    if v.is_null() {
        return None;
    }
    let cases = v["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .map(|c| CaseResult {
            id: s(&c[0]).to_owned(),
            status: status(s(&c[1])),
            xfail: c[2].as_bool().expect("xfail"),
            xpass_strict: c[3].as_bool().expect("xpass"),
            retried: false,
            message: String::new(),
        })
        .collect();
    Some(JunitReport {
        format: "pytest",
        cases,
        collection_errors: strings(&v["collection_errors"]),
        deselected: v["deselected"].as_u64().expect("deselected"),
        collection_missing: Vec::new(),
    })
}

fn criterion(expect: &Value) -> DoneCriterion {
    let n = |i: usize| expect[i].as_i64().expect("int");
    DoneCriterion {
        runner: "pytest".to_owned(),
        argv: vec!["pytest".to_owned()],
        expect: Expect {
            tests_min: n(0),
            failed: n(1),
            skipped: n(2),
        },
    }
}

// ---------------------------------------------------------------------------
// The reference's Korean sentences, rendered from the engine's values.

fn ids(list: &[String]) -> String {
    let shown = list.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
    if list.len() > 5 {
        format!("{shown} 외 {}개", list.len() - 5)
    } else {
        shown
    }
}

fn status_ko(st: CaseStatus) -> &'static str {
    match st {
        CaseStatus::Passed => "통과",
        CaseStatus::Failed => "실패",
        CaseStatus::Error => "오류",
        CaseStatus::Skipped => "건너뜀",
    }
}

fn with_status(cases: &[(String, CaseStatus)]) -> Vec<String> {
    cases
        .iter()
        .map(|(id, st)| format!("{id} ({})", status_ko(*st)))
        .collect()
}

fn ko(r: &Reason) -> String {
    match r {
        Reason::NoJunit => "JUnit 결과가 없습니다".to_owned(),
        Reason::CollectionErrors { ids: l } => {
            format!("테스트를 불러오지 못한 파일이 있습니다: {}", ids(l))
        }
        Reason::TooFewRan { ran, min } => {
            format!("실행된 테스트가 {ran}개로 최소 {min}개보다 적습니다")
        }
        Reason::TooManyFailed {
            count,
            allowed,
            ids: l,
        } => format!(
            "실패한 테스트가 {count}개로 허용 {allowed}개를 넘습니다: {}",
            ids(l)
        ),
        Reason::TooManySkipped {
            total,
            allowed,
            skip,
            xfail,
            deselect,
        } => format!(
            "건너뛴 테스트가 {total}개로 허용 {allowed}개를 넘습니다 \
             (skip {skip}, xfail {xfail}, deselect {deselect})"
        ),
        Reason::AcceptanceNotCollected { ids: l } => {
            format!("수락 테스트가 수집되지 않았습니다: {}", ids(l))
        }
        Reason::AcceptanceNotPassed { cases } => format!(
            "수락 테스트가 통과하지 못했습니다: {}",
            ids(&with_status(cases))
        ),
        Reason::ExitWithoutFailure { code } => {
            format!("테스트 명령이 종료 코드 {code}로 끝났는데 실패 기록이 없습니다")
        }
        Reason::RedLoadErrors { ids: l } => format!(
            "테스트를 불러오지 못한 파일이 있습니다 (문법·임포트 오류): {}",
            ids(l)
        ),
        Reason::TooFewCollected { collected, min } => {
            format!("수집된 테스트가 {collected}개로 최소 {min}개보다 적습니다")
        }
        Reason::NoAcceptanceIds => "확인할 수락 test_id가 없습니다".to_owned(),
        Reason::RedNotCollected { ids: l } => format!("수집되지 않은 테스트: {}", ids(l)),
        Reason::Vacuous { ids: l } => format!(
            "구현 전인데 이미 통과하는 테스트 (공허한 테스트): {}",
            ids(l)
        ),
        Reason::SkippedOrXfail { ids: l } => {
            format!("건너뛰거나 xfail로 표시된 테스트: {}", ids(l))
        }
        Reason::SetupError { ids: l } => format!(
            "테스트 본문이 아니라 준비 단계에서 오류가 난 테스트: {}",
            ids(l)
        ),
        Reason::StrictXfailOnly { ids: l } => {
            format!("strict xfail 표시로만 실패한 테스트: {}", ids(l))
        }
        Reason::BasePassingMissing { ids: l } => {
            format!("기준에서 통과하던 테스트가 사라졌습니다: {}", ids(l))
        }
        Reason::BasePassingBroken { cases } => format!(
            "기준에서 통과하던 테스트가 통과하지 못합니다: {}",
            ids(&with_status(cases))
        ),
        Reason::SkippedGrew { base, cand } => {
            format!("건너뛴 테스트(skip·xfail·deselect)가 {base}개에서 {cand}개로 늘었습니다")
        }
    }
}

fn refused_ko(r: &Refused) -> Value {
    let text = match r {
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
        Refused::UnsupportedRunner(runner) => {
            format!("지원하지 않는 테스트 러너입니다: {runner}")
        }
        Refused::Invalid(_) => return json!({ "value_error": true }),
    };
    json!({ "refused": text })
}

fn reasons_ko(list: &[Reason]) -> Vec<String> {
    list.iter().map(ko).collect()
}

fn counts(list: &[(&str, u64)]) -> Value {
    list.iter()
        .map(|(k, v)| ((*k).to_owned(), json!(v)))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

// ---------------------------------------------------------------------------

#[test]
fn injection_matches() {
    let mut plans = 0;
    for c in cases("inject") {
        let crit = DoneCriterion {
            runner: s(&c[0]).to_owned(),
            argv: strings(&c[1]),
            expect: Expect {
                tests_min: 1,
                failed: 0,
                skipped: 0,
            },
        };
        let got = match cr::inject_junit(&crit, s(&c[2])) {
            Ok(plan) => {
                plans += 1;
                json!({ "plan": {
                    "argv": plan.argv,
                    "env": plan.env.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>(),
                    "junit_path": plan.junit_path,
                    "runner": plan.runner,
                }})
            }
            Err(e) => refused_ko(&e),
        };
        assert_eq!(
            got, c[3],
            "runner {:?} argv {:?} path {:?}",
            c[0], c[1], c[2]
        );
    }
    assert!(plans > 500, "too few plans: {plans}");
}

#[test]
fn test_id_matching_matches() {
    let mut hits = 0;
    for c in cases("match") {
        let rep = report(&c[0]).expect("report");
        let got: Vec<&str> = cr::match_test_ids(s(&c[1]), &rep)
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        hits += usize::from(!got.is_empty());
        assert_eq!(json!(got), c[2], "required {:?} in {:?}", c[1], c[0]);
    }
    assert!(hits > 1000, "too few matches: {hits}");
}

#[test]
fn pass_rule_matches() {
    let mut passed = 0;
    for c in cases("evaluate") {
        let rep = report(&c[0]);
        let code = c[3].as_i64();
        let res = cr::evaluate(&criterion(&c[1]), rep.as_ref(), &strings(&c[2]), code);
        passed += usize::from(res.passed);
        let got = json!({
            "passed": res.passed,
            "reasons": reasons_ko(&res.reasons),
            "counts": counts(&res.counts),
        });
        assert_eq!(
            got, c[4],
            "report {:?} expect {:?} ids {:?} exit {:?}",
            c[0], c[1], c[2], c[3]
        );
    }
    assert!(passed > 50, "too few passing runs: {passed}");
}

#[test]
fn red_check_matches() {
    let mut ok = 0;
    for c in cases("red") {
        let rep = report(&c[0]);
        let res = cr::red_check(&criterion(&c[1]), rep.as_ref(), &strings(&c[2]));
        ok += usize::from(res.ok);
        let got = json!({
            "ok": res.ok,
            "reasons": reasons_ko(&res.reasons),
            "counts": counts(&res.counts),
        });
        assert_eq!(
            got, c[3],
            "report {:?} expect {:?} ids {:?}",
            c[0], c[1], c[2]
        );
    }
    assert!(ok > 10, "too few red runs: {ok}");
}

#[test]
fn baseline_matches() {
    for c in cases("baseline") {
        let base = report(&c[0]).expect("base");
        let cand = report(&c[1]).expect("cand");
        let got = reasons_ko(&cr::compare_with_baseline(&base, &cand));
        assert_eq!(json!(got), c[2], "base {:?} cand {:?}", c[0], c[1]);
    }
}

#[test]
fn flaky_decision_matches() {
    let runs = |v: &Value| -> Vec<Option<CaseStatus>> {
        v.as_array()
            .expect("runs")
            .iter()
            .map(|x| x.as_str().map(status))
            .collect()
    };
    for c in cases("flaky") {
        let got = cr::flaky_decision(c[0].as_bool().expect("bool"), &runs(&c[1]), &runs(&c[2]));
        assert_eq!(
            got.map(FlakyDecision::as_str),
            Some(s(&c[3])),
            "acceptance {:?} base {:?} cand {:?}",
            c[0],
            c[1],
            c[2]
        );
    }
    assert_eq!(cr::flaky_decision(false, &[], &[]), None);
}
