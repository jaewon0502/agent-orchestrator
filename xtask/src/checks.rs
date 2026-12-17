//! An offline slice of dev/cli.py and dev/checks.py. Validate the entire selection
//! before running anything. Host measurements require an explicit selection.

mod catalog;
mod facts;
mod fixtures;
#[cfg(any(test, target_os = "linux"))]
mod linux;
mod local;
#[cfg(any(test, target_os = "macos"))]
mod mac;

use std::process::ExitCode;
use std::time::Instant;

use catalog::{Action, CHECKS, Check};
use serde_json::{Value, json};

const USAGE: &str =
    "xtask checks list|status|run [--kind free|paid|manual|all] [--only ID ...] [--json]
list는 점검 목록, status는 실행 가능 여부만 표시합니다.
run은 기본으로 무료 항목을 선택하고 합성 자료만 검사합니다.
호스트 측정은 현재 운영체제에 맞는 ID를 --only로 지정할 때만 실행합니다.
--only는 종류와 관계없이 순서대로 한 번씩 선택합니다.
계정 조회나 유료 항목이 하나라도 있으면 선택 전체를 실행하지 않습니다.";

#[derive(Clone, Copy)]
enum Local {
    Redaction,
    Settings,
    Fixtures,
    Measure,
}

#[derive(PartialEq, Eq)]
enum Mode {
    List,
    Status,
    Run,
}

struct Request {
    mode: Mode,
    json: bool,
    explicit: bool,
    selected: Vec<&'static Check>,
}

fn parse(args: &[&str]) -> Result<Request, &'static str> {
    let (mode, mut rest) = match args {
        ["list", rest @ ..] => (Mode::List, rest),
        ["status", rest @ ..] => (Mode::Status, rest),
        ["run", rest @ ..] => (Mode::Run, rest),
        _ => return Err(USAGE),
    };
    let mut kind = None;
    let mut selected: Vec<&Check> = Vec::new();
    let mut json = false;
    while !rest.is_empty() {
        match rest {
            ["--json", tail @ ..] if !json => {
                json = true;
                rest = tail;
            }
            [
                "--kind",
                value @ ("free" | "paid" | "manual" | "all"),
                tail @ ..,
            ] if kind.is_none() => {
                kind = Some(*value);
                rest = tail;
            }
            ["--only", ids @ ..] => {
                let end = ids
                    .iter()
                    .position(|s| s.starts_with('-'))
                    .unwrap_or(ids.len());
                if end == 0 {
                    return Err(USAGE);
                }
                for name in &ids[..end] {
                    let check = CHECKS
                        .iter()
                        .find(|c| c.id == *name)
                        .ok_or("알 수 없는 점검 ID입니다.")?;
                    if !selected.iter().any(|c| c.id == *name) {
                        selected.push(check);
                    }
                }
                rest = &ids[end..];
            }
            // Do not echo unrecognized options, paths or check identifiers.
            _ => return Err(USAGE),
        }
    }
    let explicit = !selected.is_empty();
    if !explicit {
        let kind = kind.unwrap_or(if mode == Mode::Run { "free" } else { "all" });
        selected.extend(CHECKS.iter().filter(|c| kind == "all" || c.kind() == kind));
    }
    Ok(Request {
        mode,
        json,
        explicit,
        selected,
    })
}

fn metadata(c: &Check) -> Value {
    let (calls, route) = match c.action {
        Action::Paid(0) => (0, "google_plan_account"),
        Action::Paid(n) if c.harness() == Some("claude") => (n, "claude_plan"),
        Action::Paid(n) => (n, "google_plan"),
        _ => (0, "none"),
    };
    json!({
        "id":c.id, "title":c.title, "source":c.source, "kind":c.kind(),
        "harness":c.harness(), "expected_calls":calls, "route":route,
        "dangerous":c.dangerous(), "notes":c.reason(),
    })
}

fn readiness(action: Action) -> &'static str {
    match action {
        Action::Run(_) => "ready",
        Action::Unavailable(_) => "unavailable",
        Action::Paid(_) => "confirmation_required",
        Action::Manual => "needs_manual",
    }
}

fn catalog(req: &Request) -> Value {
    let mut counts = json!({"ready":0,"unavailable":0,"confirmation_required":0,"needs_manual":0});
    let mut entries = Vec::new();
    for c in &req.selected {
        let mut row = metadata(c);
        let status = readiness(c.action);
        row["status"] = json!(status);
        counts[status] = json!(counts[status].as_u64().unwrap() + 1);
        entries.push(row);
    }
    let mut data = json!({"checks":entries});
    if req.mode == Mode::Status {
        data["counts"] = counts;
    }
    data
}

fn run(req: &Request, mut probe: impl FnMut(Local) -> (bool, Value)) -> (Value, u8) {
    // Refuse the whole selection before the first check, including mixed --only lists.
    let refused = req
        .selected
        .iter()
        .any(|c| matches!(c.action, Action::Paid(_)));
    let mut counts = json!({"pass":0,"fail":0,"skip":0,"needs_manual":0});
    let mut results = Vec::new();
    for c in &req.selected {
        let mut row = metadata(c);
        let started = Instant::now();
        let (status, evidence) = match c.action {
            Action::Run(_) if refused => {
                row["notes"] = json!("승인이 필요한 점검이 함께 선택되어 실행하지 않음");
                ("skip", json!({}))
            }
            Action::Run(Local::Measure) if !req.explicit => ("skip", json!({})),
            Action::Run(local) => {
                let (ok, evidence) = probe(local);
                if matches!(local, Local::Measure) {
                    row["notes"] = json!(measurement_note(&evidence));
                }
                (if ok { "pass" } else { "fail" }, evidence)
            }
            Action::Manual => ("needs_manual", json!({})),
            Action::Unavailable(_) | Action::Paid(_) => ("skip", json!({})),
        };
        row["status"] = json!(status);
        row["evidence"] = evidence;
        row["duration_s"] = json!((started.elapsed().as_secs_f64() * 1000.).round() / 1000.);
        counts[status] = json!(counts[status].as_u64().unwrap() + 1);
        results.push(row);
    }
    let code = if refused {
        2
    } else {
        u8::from(counts["fail"] != 0)
    };
    (
        json!({"results":results,"counts":counts,"exit_code":code}),
        code,
    )
}

fn measurement_note(evidence: &Value) -> String {
    const GIB: f64 = (1u64 << 30) as f64;
    if let Some(bytes) = evidence["mem_available"].as_f64() {
        return format!("MemAvailable {:.2} GiB", bytes / GIB);
    }
    if let Some(h) = evidence["h_bytes"].as_f64() {
        let pressure = evidence["pressure"].as_str().unwrap_or("unknown");
        return format!("H {:.2} GiB, 메모리 압박 {pressure}", h / GIB);
    }
    "호스트의 필수 메모리 측정값을 읽을 수 없습니다.".to_owned()
}

fn label(key: &str) -> &str {
    match key {
        "free" => "무료",
        "paid" => "유료",
        "manual" => "수동",
        "ready" => "로컬 실행 가능",
        "unavailable" => "미지원",
        "confirmation_required" => "별도 승인 필요",
        "needs_manual" => "사람 확인 필요",
        "skip" => "건너뜀",
        "pass" => "통과",
        "fail" => "실패",
        _ => key,
    }
}

fn show(req: &Request, data: &Value) {
    let rows = if req.mode == Mode::Run {
        &data["results"]
    } else {
        &data["checks"]
    };
    for (check, row) in req.selected.iter().zip(rows.as_array().unwrap()) {
        let group = label(check.kind());
        let status = label(row["status"].as_str().unwrap());
        println!("[{group}] {} · {} · {status}", check.id, check.title);
        if req.mode != Mode::List {
            println!("  {}", row["notes"].as_str().unwrap());
            if let Some(cases) = row["evidence"]["cases"].as_array() {
                for case in cases.iter().filter(|case| case["ok"] == false) {
                    let actual = case["got"].as_str().unwrap_or("형식 오류");
                    println!(
                        "  {} · 예상 {} · 관찰 {actual}",
                        case["id"], case["expected"]
                    );
                }
            }
        } else if let Action::Paid(calls) = check.action {
            let warning = if check.dangerous() {
                " · 로그인 상태 변경 위험"
            } else {
                ""
            };
            println!("  모델 호출 상한 {calls}회{warning}");
        }
    }
    if let Some(counts) = data["counts"].as_object() {
        let totals = counts
            .iter()
            .map(|(s, n)| format!("{} {n}", label(s)))
            .collect::<Vec<_>>();
        println!("합계 {}개 · {}", req.selected.len(), totals.join(", "));
    }
}

pub fn command(args: &[&str]) -> ExitCode {
    if args == ["--help"] {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let req = match parse(args) {
        Ok(req) => req,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };
    let (data, code) = if req.mode == Mode::Run {
        run(&req, local::probe)
    } else {
        (catalog(&req), 0)
    };
    if req.json {
        println!("{data}");
    } else {
        show(&req, &data);
    }
    ExitCode::from(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_native_measurements_dispatch_and_failures_propagate() {
        let req = parse(&["run", "--kind", "free"]).unwrap();
        run(&req, |check| {
            assert!(!matches!(check, Local::Measure));
            (true, json!({}))
        });

        for (id, native, field) in [
            (
                "measure-linux-once",
                cfg!(target_os = "linux"),
                "mem_available",
            ),
            ("measure-mac-once", cfg!(target_os = "macos"), "h_bytes"),
        ] {
            let req = parse(&["run", "--only", id]).unwrap();
            for ok in [true, false] {
                let (data, code) = run(&req, |check| {
                    assert!(native && matches!(check, Local::Measure));
                    (ok, json!({field: ok.then_some(1 << 30)}))
                });
                let row = &data["results"][0];
                assert_eq!(code, u8::from(native && !ok));
                if native {
                    assert_eq!(row["status"], if ok { "pass" } else { "fail" });
                    assert_eq!(row["evidence"][field].is_number(), ok);
                    assert_eq!(row["notes"].as_str().unwrap().contains("1.00 GiB"), ok);
                } else {
                    assert_eq!(row["status"], "skip");
                    assert_eq!(row["evidence"], json!({}));
                }
            }
        }
    }

    #[test]
    fn a_failure_does_not_hide_later_results() {
        let req = parse(&["run", "--only", "settings-watch", "fixtures-classify"]).unwrap();
        let (data, code) = run(&req, |c| (matches!(c, Local::Fixtures), json!({})));
        assert_eq!(code, 1);
        assert_eq!(
            data["counts"],
            json!({"pass":1,"fail":1,"skip":0,"needs_manual":0})
        );
        assert_eq!(data["results"][0]["status"], "fail");
        assert_eq!(data["results"][1]["status"], "pass");
    }

    #[test]
    fn a_late_account_query_blocks_even_an_earlier_local_check() {
        let req = parse(&[
            "run",
            "--only",
            "settings-watch",
            "measure-linux-once",
            "measure-mac-once",
            "agy-models",
        ])
        .unwrap();
        let (data, code) = run(&req, |_| panic!("no dispatch allowed"));
        assert_eq!(code, 2);
        assert_eq!(data["counts"]["skip"], 4);
    }
}
