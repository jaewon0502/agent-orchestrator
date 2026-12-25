//! What a turn prints reaches the caller while the worker is still running.
use super::{Fixture, TIME, observe};
use orch_adapter_codex::{Cancel, Failure, LiveTurn, Report, RunFailure, Stop, UntrustedText};
use orch_harness::{Event, EventBody};
use serde_json::{Value, json};
use std::{cell::Cell, fs};

type Heard = Vec<(String, Vec<Event>)>;

fn run(
    f: &Fixture,
    prompt: &str,
    cancel: &Cancel,
    mut hear: impl FnMut(&str),
) -> (Heard, Result<Report<UntrustedText>, RunFailure>) {
    let mut lines = Vec::new();
    let released = Cell::new(false);
    let result = f.spec().run_reserved_live(
        f.reserve().unwrap(),
        LiveTurn {
            prompt,
            heard: &mut |line, events| {
                lines.push((line.to_owned(), events));
                hear(line);
            },
        },
        TIME,
        cancel,
        Stop::IMMEDIATE,
        observe(f, &released),
    );
    assert!(released.get(), "{prompt}");
    assert!(f.reserve().is_ok(), "{prompt}");
    (lines, result)
}

fn types(lines: &[(String, Vec<Event>)]) -> Vec<String> {
    lines
        .iter()
        .map(|(line, _)| {
            let value: Value = serde_json::from_str(line).unwrap();
            value["type"].as_str().unwrap().to_owned()
        })
        .collect()
}

#[test]
fn a_tool_is_heard_before_the_worker_goes_on() {
    let f = Fixture::new();
    let (lines, result) = run(&f, "live", &Cancel::new(), |line| {
        if line.contains("item.started") {
            fs::write(f.login.join("heard"), "").unwrap();
        }
    });
    // The fake waits for that file, so lines told only at the end would time it out.
    let report = result.unwrap();
    assert_eq!(report.text.as_untrusted(), "완료 · UsageLimitReached");
    assert_eq!(
        types(&lines),
        [
            "thread.started",
            "turn.started",
            "item.started",
            "item.completed",
            "turn.completed"
        ]
    );
    let [event] = lines[2].1.as_slice() else {
        panic!("one tool start expected")
    };
    let EventBody::ToolUse(tool) = &event.body else {
        panic!("a tool start expected")
    };
    assert_eq!(
        (tool.name.as_str(), &tool.input),
        ("command_execution", &json!("cargo test"))
    );
}

#[test]
fn a_refused_line_is_not_heard_and_the_lines_before_it_are() {
    let f = Fixture::new();
    for (prompt, reason, heard) in [
        ("web-search", Failure::Drift, 2),
        ("duplicate-completion", Failure::MalformedOutput, 4),
        ("malformed", Failure::MalformedOutput, 0),
    ] {
        let (lines, result) = run(&f, prompt, &Cancel::new(), |_| ());
        assert_eq!(result.err().unwrap().reason, reason, "{prompt}");
        assert_eq!(lines.len(), heard, "{prompt}");
    }
}

#[test]
fn a_cancellation_while_hearing_stops_the_turn() {
    let f = Fixture::new();
    let cancel = Cancel::new();
    let (lines, result) = run(&f, "live", &cancel, |line| {
        if line.contains("item.started") {
            cancel.cancel();
        }
    });
    assert_eq!(result.err().unwrap().reason, Failure::Timeout);
    assert_eq!(
        types(&lines),
        ["thread.started", "turn.started", "item.started"]
    );
}
