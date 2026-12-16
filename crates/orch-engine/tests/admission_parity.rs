//! Parity of `orch_engine::admission` with the frozen Python reference
//! (`src/orch/admission.py`).
//!
//! The driver (`tests/parity/admission_driver.py`) builds seeded cases and prints each with
//! the reference's answer: the constants, percentiles, priors and expected peaks, victims,
//! re-admission margins, Mac and Linux admission decisions on generated windows, and the
//! admission gate and shed controller driven through generated call sequences. The
//! reference speaks Korean; this test renders the engine's reasons into the same sentences,
//! so the comparison is on the exact text `orch top` shows, numbers included.
//!
//! A missing `python3` or an unimportable reference fails the test with the reason: it never
//! skips.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use orch_contract::shared::CardKind;
use orch_engine::admission::{self as a, Decision, Num, ShedState, Why};
use serde_json::Value;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

static REFERENCE: LazyLock<Value> = LazyLock::new(|| {
    let root = repo_root();
    let out = Command::new("python3")
        .arg("-I")
        .arg(root.join("crates/orch-engine/tests/parity/admission_driver.py"))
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
    v.as_str().expect("a string")
}

fn i(v: &Value) -> i64 {
    v.as_i64().expect("an int")
}

fn f(v: &Value) -> f64 {
    v.as_f64().expect("a number")
}

fn oi(v: &Value) -> Option<i64> {
    v.as_i64()
}

fn of(v: &Value) -> Option<f64> {
    v.as_f64()
}

fn ob(v: &Value) -> Option<bool> {
    v.as_bool()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .expect("a list")
        .iter()
        .map(|x| s(x).to_string())
        .collect()
}

// ---------------------------------------------------------------------------
// Korean rendering, as the reference words it

fn gib(n: i64) -> String {
    format!("{:.1}GiB", n as f64 / a::GIB as f64)
}

fn mbps(n: f64) -> String {
    format!("{:.1}MB/s", n / a::MB as f64)
}

fn pct(x: f64) -> String {
    format!("{:.0}%", x * 100.0)
}

fn ko(w: &Why) -> String {
    match w {
        Why::NoSample => "측정값 없음".into(),
        Why::Stale { age_s } => format!("측정값이 오래됨({age_s:.0}초 전)"),
        Why::MemoryShort { margin, reserve } => {
            format!(
                "메모리 여유 부족: 남는 양 {} < 예비분 {}",
                gib(*margin),
                gib(*reserve)
            )
        }
        Why::PressureCritical => "메모리 압박 긴급".into(),
        Why::PressureUnknown => "메모리 압박 단계를 읽지 못함".into(),
        Why::PressureWarn => "메모리 압박 경고(일반 모드는 보통일 때만 받음)".into(),
        Why::SwapInFast { bps } => format!("스왑 읽기 빠름: {}", mbps(*bps)),
        Why::SwapOutFast { bps } => format!("스왑 쓰기 빠름: {}", mbps(*bps)),
        Why::SwapGrowth { per_min } => {
            format!("스왑 사용량 증가: 분당 {:.0}MB", per_min / a::MB as f64)
        }
        Why::Compressor { ratio, limit } => {
            format!("압축 공간 사용률 {} ≥ {}", pct(*ratio), pct(*limit))
        }
        Why::MacDiskShort { free, floor } => {
            format!("디스크 부족: {} < {}", gib(*free), gib(*floor))
        }
        Why::CpuBusy { per_cpu } => {
            format!(
                "CPU 바쁨: 부하/코어 {per_cpu:.2} ≥ {}",
                a::LOAD_PER_CPU_ADMIT
            )
        }
        Why::ProcsNearLimit { procs, new, limit } => {
            format!("프로세스 수 한도 근접: {procs}+{new} / {limit}")
        }
        Why::MemAvailableUnread => "MemAvailable을 읽지 못함".into(),
        Why::PsiMemSome { pct } => format!("메모리 PSI some {pct:.1}% ≥ 5%"),
        Why::PsiMemFull { pct } => format!("메모리 PSI full {pct:.1}% ≥ 0.5%"),
        Why::CgroupHigh => "스왑 없는 장소에서 작업자가 memory.high에 닿음".into(),
        Why::LinuxDiskShort { left } => {
            format!(
                "디스크 부족: 남는 양 {} < {}",
                gib(*left),
                gib(a::LINUX_DISK_FLOOR)
            )
        }
        Why::PsiCpuSome { pct } => format!("CPU PSI some {pct:.1}% ≥ 20%"),
        Why::SwapInHeld => "스왑 읽기가 60초 넘게 빠름".into(),
        Why::PsiFullHeld => "메모리 PSI full ≥ 5%가 30초".into(),
        Why::Oom => "OOM 발생".into(),
        Why::Clearing { since_s } => format!("압박이 풀린 지 {since_s:.0}초: 60초 기다림"),
        Why::Resting { minutes } => format!("덜어낸 뒤 쉬는 중: {minutes}분 남음"),
        Why::MissingStage3 => "측정 실패: 마지막 측정이 긴급 단계라 계속 덜어냄".into(),
    }
}

fn num(v: &Num) -> Value {
    match v {
        Num::None => Value::Null,
        Num::Int(x) => Value::from(*x),
        Num::Float(x) => Value::from(*x),
        Num::Bool(x) => Value::from(*x),
        Num::Str(x) => Value::from(x.as_str()),
    }
}

fn check_decision(got: &Decision, want: &Value, ctx: &str) {
    assert_eq!(got.admit, want["admit"].as_bool().unwrap(), "{ctx}");
    let reasons: Vec<String> = got.reasons.iter().map(ko).collect();
    assert_eq!(reasons, strings(&want["reasons"]), "{ctx}");
    let nums: Vec<Value> = got
        .numbers
        .0
        .iter()
        .map(|(k, v)| Value::Array(vec![Value::from(*k), num(v)]))
        .collect();
    assert_eq!(&Value::Array(nums), &want["numbers"], "{ctx}");
}

fn check_state(got: Option<&ShedState>, want: &Value, ctx: &str) {
    let Some(got) = got else {
        assert!(want.is_null(), "{ctx}: none, want {want}");
        return;
    };
    assert!(!want.is_null(), "{ctx}: got {got:?}");
    assert_eq!(i64::from(got.stage), i(&want["stage"]), "{ctx}");
    assert_eq!(
        got.admit_stopped,
        want["admit_stopped"].as_bool().unwrap(),
        "{ctx}"
    );
    assert_eq!(got.shed_now, want["shed_now"].as_bool().unwrap(), "{ctx}");
    let reasons: Vec<String> = got.reasons.iter().map(ko).collect();
    assert_eq!(reasons, strings(&want["reasons"]), "{ctx}");
    assert_eq!(got.rest_until, of(&want["rest_until"]), "{ctx}");
    assert_eq!(
        got.readmit_gap_workers,
        i(&want["readmit_gap_workers"]),
        "{ctx}"
    );
    assert_eq!(got.pressured, want["pressured"].as_bool().unwrap(), "{ctx}");
}

// ---------------------------------------------------------------------------
// Inputs

fn mac_point(v: &Value) -> a::MacPoint {
    a::MacPoint {
        ts: f(&v["ts"]),
        h: i(&v["h"]),
        pressure: s(&v["pressure"]).to_string(),
        swapin_bps: of(&v["swapin_bps"]),
        swapout_bps: of(&v["swapout_bps"]),
        swap_used: oi(&v["swap_used"]),
        swap_growth_per_min: of(&v["swap_growth_per_min"]),
        compressor_ratio: of(&v["compressor_ratio"]),
        disk_free: oi(&v["disk_free"]),
        load1: of(&v["load1"]),
        ncpu: oi(&v["ncpu"]),
        user_procs: oi(&v["user_procs"]),
        proc_limit: oi(&v["proc_limit"]),
        vm_running: ob(&v["vm_running"]),
        vm_footprint: oi(&v["vm_footprint"]),
    }
}

fn linux_point(v: &Value) -> a::LinuxPoint {
    a::LinuxPoint {
        ts: f(&v["ts"]),
        mem_available: oi(&v["mem_available"]),
        mem_total: oi(&v["mem_total"]),
        swap_total: oi(&v["swap_total"]),
        psi_mem_some: of(&v["psi_mem_some"]),
        psi_mem_full: of(&v["psi_mem_full"]),
        psi_cpu_some: of(&v["psi_cpu_some"]),
        disk_free: oi(&v["disk_free"]),
        oom_kill: oi(&v["oom_kill"]),
        cgroup_high_increase: i(&v["cgroup_high_increase"]),
        load1: of(&v["load1"]),
        ncpu: oi(&v["ncpu"]),
        user_procs: oi(&v["user_procs"]),
        proc_limit: oi(&v["proc_limit"]),
    }
}

fn reservations(v: &Value) -> Vec<a::Reservation> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|r| a::Reservation {
            attempt_id: s(&r[0]).to_string(),
            expected_peak: i(&r[1]),
            current: i(&r[2]),
            memory_max: oi(&r[3]),
        })
        .collect()
}

fn baseline(v: &Value) -> a::SwapBaseline {
    a::SwapBaseline {
        swapin_bps: f(&v[0]),
        swapout_bps: f(&v[1]),
        growth_per_min: f(&v[2]),
    }
}

fn mode(v: &Value) -> a::Mode {
    match s(v) {
        "max" => a::Mode::Max,
        "normal" => a::Mode::Normal,
        other => panic!("mode {other}"),
    }
}

fn card_kind(v: &Value) -> CardKind {
    match s(v) {
        "build" => CardKind::Build,
        "test" => CardKind::Test,
        "plan" => CardKind::Plan,
        "chore" => CardKind::Chore,
        other => panic!("card kind {other}"),
    }
}

// ---------------------------------------------------------------------------
// Tests

#[test]
fn constants_match_python() {
    let c = &REFERENCE["constants"];
    for m in [a::Mode::Max, a::Mode::Normal] {
        assert_eq!(m.reserve(), i(&c["reserve"][m.as_str()]));
        let admits: Vec<String> = ["critical", "normal", "warn"]
            .into_iter()
            .filter(|l| m.admits_pressure(l))
            .map(String::from)
            .collect();
        assert_eq!(admits, strings(&c["admit_pressure"][m.as_str()]));
    }
    let ours = [
        a::SWAP_RATE_ADMIT_BPS,
        a::SWAP_GROWTH_ADMIT_PER_MIN,
        a::COMPRESSOR_ADMIT_STOP,
        a::COMPRESSOR_SHED,
        a::MAC_DISK_FLOOR as f64,
        a::DISK_SWAP_GROWTH_FACTOR as f64,
        a::SWAP_GROWTH_LOOKBACK_S,
        a::LOAD_PER_CPU_ADMIT,
        a::PROC_LIMIT_SHARE,
        a::NEW_WORKER_PROCS as f64,
        a::H_WINDOW_S,
        a::H_PERCENTILE,
        a::RATE_WINDOW_S,
        a::STALE_PERIODS,
        a::MAC_PERIOD_S,
        a::LINUX_LOCAL_PERIOD_S,
        a::LINUX_REMOTE_PERIOD_S,
        a::LINUX_RESERVE_MIN as f64,
        a::LINUX_RESERVE_RAM_SHARE,
        a::LINUX_DISK_FLOOR as f64,
        a::NEW_WORKER_DISK_PRIOR as f64,
        a::NEW_WORKER_CPU_PRIOR,
        a::CGROUP_HIGH_LOOKBACK_S,
        a::PSI_MEMORY_SOME_ADMIT,
        a::PSI_MEMORY_FULL_ADMIT,
        a::PSI_MEMORY_FULL_SHED,
        a::PSI_CPU_SOME_ADMIT,
        a::LEARN_MIN_SAMPLES as f64,
        a::LEARN_PERCENTILE,
        a::LEARN_MARGIN,
        a::PRIOR_UNKNOWN_HARNESS as f64,
        a::PRIOR_TEST_EXTRA as f64,
        a::PRIOR_BUILD_EXTRA as f64,
        a::STABLE_S,
        a::MAX_WAIT_S,
        a::STAGE2_HOLD_S,
        a::SWAPIN_SHED_OVER_BASELINE_BPS,
        a::SWAPIN_SHED_HOLD_S,
        a::PSI_FULL_SHED_HOLD_S,
        a::OOM_STAGE3_HOLD_S,
        a::SHED_INTERVAL_S,
        a::READMIT_CLEAR_S,
        a::SHED_REST_S[0],
        a::SHED_REST_S[1],
        a::SHED_REST_S[2],
        a::SHED_REST_RESET_S,
        a::READMIT_GAP_WORKERS as f64,
        a::MISSING_STAGE3_HOLD_S,
    ];
    let want: Vec<f64> = c["numbers"].as_array().unwrap().iter().map(f).collect();
    assert_eq!(ours[..], want[..]);
    let mut headless: Vec<(String, i64)> = a::PRIOR_HEADLESS_BYTES
        .iter()
        .map(|(h, b)| ((*h).to_string(), *b))
        .collect();
    headless.sort();
    let want: Vec<(String, i64)> = c["prior_headless"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| (s(&x[0]).to_string(), i(&x[1])))
        .collect();
    assert_eq!(headless, want);
}

#[test]
fn small_rules_match_python() {
    for c in cases("percentiles") {
        let vals: Vec<i64> = c[0].as_array().unwrap().iter().map(i).collect();
        assert_eq!(a::percentile(&vals, f(&c[1])), Some(i(&c[2])), "{c}");
    }
    for c in cases("priors") {
        let got = a::prior_peak(s(&c[0]), card_kind(&c[1]), ob(&c[2]), ob(&c[3]));
        assert_eq!(got, i(&c[4]), "{c}");
    }
    for c in cases("peaks") {
        let obs: Vec<i64> = c[0].as_array().unwrap().iter().map(i).collect();
        let drops: Vec<i64> = c[2].as_array().unwrap().iter().map(i).collect();
        assert_eq!(a::expected_peak(&obs, i(&c[1]), &drops), i(&c[3]), "{c}");
    }
    for c in cases("vm") {
        let p = a::MacPoint {
            vm_running: ob(&c[0]),
            vm_footprint: oi(&c[1]),
            ..a::MacPoint::default()
        };
        assert_eq!(a::mac_vm_held_back(&p, i(&c[2])), i(&c[3]), "{c}");
    }
    for c in cases("held_backs") {
        let state = ShedState {
            stage: 0,
            admit_stopped: false,
            shed_now: false,
            reasons: Vec::new(),
            rest_until: None,
            readmit_gap_workers: i(&c[1]),
            pressured: false,
        };
        let got = a::readmit_held_back(&state, &reservations(&c[0]), i(&c[2]));
        assert_eq!(got, i(&c[3]), "{c}");
    }
}

#[test]
fn victims_match_python() {
    let mut picked = 0;
    for c in cases("victims") {
        let cands: Vec<a::ShedCandidate> = c[0]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| a::ShedCandidate {
                attempt_id: s(&x["attempt_id"]).to_string(),
                started_at: f(&x["started_at"]),
                priority: i(&x["priority"]),
                recent_progress: f(&x["recent_progress"]),
                duplicate_suspect: x["duplicate_suspect"].as_bool().unwrap(),
                merging: x["merging"].as_bool().unwrap(),
                judge: x["judge"].as_bool().unwrap(),
                broker_action: x["broker_action"].as_bool().unwrap(),
                commander: x["commander"].as_bool().unwrap(),
            })
            .collect();
        let got =
            a::pick_victim(&cands).map(|v| cands.iter().position(|x| std::ptr::eq(x, v)).unwrap());
        // The reference names the victim by equality; the first equal candidate.
        let got = got.map(|k| cands.iter().position(|x| *x == cands[k]).unwrap());
        assert_eq!(got.map(|k| k as u64), c[1].as_u64(), "{c}");
        picked += usize::from(got.is_some());
    }
    assert!(picked > 500);
}

#[test]
fn mac_decisions_match_python() {
    let mut admitted = 0;
    for (n, c) in cases("mac").iter().enumerate() {
        let pts: Vec<a::MacPoint> = c["points"]
            .as_array()
            .unwrap()
            .iter()
            .map(mac_point)
            .collect();
        let d = a::decide_mac(
            &pts,
            &reservations(&c["reservations"]),
            i(&c["new_peak"]),
            mode(&c["mode"]),
            f(&c["now"]),
            i(&c["held_back"]),
            &baseline(&c["baseline"]),
            i(&c["new_procs"]),
        );
        admitted += usize::from(d.admit);
        check_decision(&d, &c["got"], &format!("mac case {n}"));
    }
    assert!(admitted > 50, "admitted {admitted}");
}

#[test]
fn linux_decisions_match_python() {
    let mut admitted = 0;
    for (n, c) in cases("linux").iter().enumerate() {
        let pts: Vec<a::LinuxPoint> = c["points"]
            .as_array()
            .unwrap()
            .iter()
            .map(linux_point)
            .collect();
        let ask = a::LinuxAsk {
            period_s: f(&c["ask"]["period_s"]),
            held_back: i(&c["ask"]["held_back"]),
            new_disk: i(&c["ask"]["new_disk"]),
            new_cpu: f(&c["ask"]["new_cpu"]),
            new_procs: i(&c["ask"]["new_procs"]),
        };
        let d = a::decide_linux(
            &pts,
            &reservations(&c["reservations"]),
            i(&c["new_peak"]),
            f(&c["now"]),
            &ask,
        );
        admitted += usize::from(d.admit);
        check_decision(&d, &c["got"], &format!("linux case {n}"));
    }
    assert!(admitted > 50, "admitted {admitted}");
}

#[test]
fn gates_match_python() {
    for (n, ops) in cases("gates").iter().enumerate() {
        let mut g = a::AdmissionGate::new();
        for op in ops.as_array().unwrap() {
            let (aid, now) = (s(&op[1]), f(&op[2]));
            match s(&op[0]) {
                "admit" => g.record_admit(aid, now),
                "stable" => g.record_stable(aid, now),
                "unstable" => g.record_unstable(aid),
                "ended" => g.record_ended(aid),
                "may" => assert_eq!(
                    g.may_decide(now),
                    op[3].as_bool().unwrap(),
                    "gate {n} at {op}"
                ),
                other => panic!("op {other}"),
            }
        }
    }
}

#[test]
fn shed_sequences_match_python() {
    let mut stages = [0usize; 4];
    for (n, c) in cases("sheds").iter().enumerate() {
        let mut ctl = a::ShedController::new(
            "p",
            mode(&c["mode"]),
            baseline(&c["baseline"]),
            of(&c["period_s"]),
        );
        let mac = s(&c["kind"]) == "mac";
        for (k, op) in c["ops"].as_array().unwrap().iter().enumerate() {
            let now = f(&op[1]);
            let ctx = format!("sequence {n} op {k}: {op}");
            match s(&op[0]) {
                "missing" => check_state(ctl.on_missing(now).as_ref(), &op[4], &ctx),
                "shed" => ctl.record_shed(now),
                "update" => {
                    let p = if mac {
                        a::Point::Mac(mac_point(&op[2]))
                    } else {
                        a::Point::Linux(linux_point(&op[2]))
                    };
                    let got = ctl.update(p, now, &reservations(&op[3]));
                    stages[usize::from(got.stage)] += 1;
                    check_state(Some(&got), &op[4], &ctx);
                }
                other => panic!("op {other}"),
            }
        }
    }
    assert!(stages.iter().all(|&x| x > 100), "stages seen: {stages:?}");
}
