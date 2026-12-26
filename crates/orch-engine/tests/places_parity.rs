//! Replay the Python manager's measurement and admission decisions, including
//! the number of sampler reads. Localized reasons are compared by count.

use std::cell::Cell;
use std::path::Path;
use std::process::Command;

use orch_engine::admission::{MacPoint, Mode, Point, Reservation, ShedState};
use orch_engine::manager::places::Places;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
struct Step {
    now: f64,
    point: Option<Value>,
    sample: bool,
    shed: bool,
    mode: Option<String>,
    enabled: Option<bool>,
    vm_size: Option<i64>,
    gate: Option<(String, String)>,
    reservations: Vec<(i64, i64)>,
    peaks: Vec<i64>,
    expected: Value,
}

fn mode(name: &str) -> Mode {
    match name {
        "max" => Mode::Max,
        "normal" => Mode::Normal,
        _ => panic!("unknown mode {name}"),
    }
}

fn measurement(v: Value) -> MacPoint {
    MacPoint {
        ts: v["ts"].as_f64().unwrap(),
        h: v["h"].as_i64().unwrap(),
        pressure: v["pressure"].as_str().unwrap().to_owned(),
        swapin_bps: v["swapin_bps"].as_f64(),
        swapout_bps: v["swapout_bps"].as_f64(),
        swap_used: v["swap_used"].as_i64(),
        swap_growth_per_min: v["swap_growth_per_min"].as_f64(),
        compressor_ratio: v["compressor_ratio"].as_f64(),
        disk_free: v["disk_free"].as_i64(),
        load1: v["load1"].as_f64(),
        ncpu: v["ncpu"].as_i64(),
        user_procs: v["user_procs"].as_i64(),
        proc_limit: v["proc_limit"].as_i64(),
        vm_running: v["vm_running"].as_bool(),
        vm_footprint: v["vm_footprint"].as_i64(),
    }
}

fn facts(st: &ShedState) -> Value {
    json!({
        "stage": st.stage,
        "admit_stopped": st.admit_stopped,
        "shed_now": st.shed_now,
        "reasons": st.reasons.len(),
        "rest_until": st.rest_until,
        "readmit_gap_workers": st.readmit_gap_workers,
        "pressured": st.pressured,
    })
}

fn replay(name: &str, initial: Mode, steps: Vec<Step>) {
    let point = Cell::new(None);
    let reads = Cell::new(0);
    let mut measure = || {
        reads.set(reads.get() + 1);
        point.take()
    };
    let mut places = Places::new(&mut measure, initial);
    for step in steps {
        let now = step.now;
        if let Some(enabled) = step.enabled {
            places.mac_enabled = enabled;
        }
        if let Some(size) = step.vm_size {
            places.vm_size = size;
        }
        if let Some(m) = step.mode {
            places.set_mode(mode(&m));
        }
        if let Some((action, id)) = step.gate {
            match action.as_str() {
                "admit" => places.gate.record_admit(&id, now),
                "stable" => places.gate.record_stable(&id, now),
                "unstable" => places.gate.record_unstable(&id),
                "ended" => places.gate.record_ended(&id),
                _ => panic!("unknown gate action {action}"),
            }
        }
        let claims: Vec<_> = step
            .reservations
            .into_iter()
            .enumerate()
            .map(|(i, (expected_peak, current))| Reservation {
                attempt_id: i.to_string(),
                expected_peak,
                current,
                memory_max: None,
            })
            .collect();
        point.set(step.point.map(|v| Point::Mac(measurement(v))));
        let due = places.due(now);
        let state = if step.sample {
            places.sample(now, &claims).map(facts)
        } else {
            None
        };
        if step.shed {
            places.record_shed(now);
        }
        let due_after = places.due(now);
        let admit: Vec<_> = step
            .peaks
            .into_iter()
            .map(|peak| {
                let decision = places.admit(now, &claims, peak);
                (decision, places.blocked_reasons().len())
            })
            .collect();
        let got = json!({
            "due": due,
            "state": state,
            "due_after": due_after,
            "admit": admit,
            "reads": reads.get(),
        });
        assert_eq!(got, step.expected, "{name} at {now}s");
    }
}

#[test]
fn sampling_shedding_and_admission_match_the_manager() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = Command::new("python3")
        .arg("-I")
        .arg(root.join("tests/parity/places.py"))
        .arg(root.join("../../src"))
        .output()
        .expect("python3 must be on PATH for the parity test");
    assert!(
        out.status.success(),
        "places.py failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let traces: Vec<(String, String, Vec<Step>)> =
        serde_json::from_slice(&out.stdout).expect("driver JSON");
    assert_eq!(traces.len(), 7);
    for (name, initial, steps) in traces {
        replay(&name, mode(&initial), steps);
    }
}
