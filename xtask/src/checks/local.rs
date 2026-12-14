//! Local checks take no executable, path, adapter, or credential parameter.

use super::{Local, facts::Run, fixtures};
use orch_contract::Outcome;
use serde_json::{Value, json};

pub(super) fn probe(local: Local) -> (bool, Value) {
    match local {
        Local::Fixtures => fixtures::classify(),
        Local::Redaction => fixtures::redaction(),
        Local::Settings => settings(),
        #[cfg(target_os = "linux")]
        Local::Measure => super::linux::probe(),
        #[cfg(target_os = "macos")]
        Local::Measure => super::mac::probe(),
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        Local::Measure => unreachable!("no host probe in this platform's catalog"),
    }
}

// For the small in-memory fakes compare the bytes directly. As in
// settings_watch.diff, an unwatched path differs from a watched missing file.
type Snapshot<'a> = &'a [(&'a str, Option<&'a [u8]>)];

fn changed<'a>(before: Snapshot<'a>, after: Snapshot<'a>) -> Vec<&'a str> {
    let mut changes = Vec::new();
    for &(name, value) in before {
        if after.iter().find(|(key, _)| *key == name).map(|(_, v)| *v) != Some(value) {
            changes.push(name);
        }
    }
    for &(name, _) in after {
        if !before.iter().any(|(key, _)| *key == name) {
            changes.push(name);
        }
    }
    changes
}

fn settings() -> (bool, Value) {
    let before: Snapshot = &[
        ("settings", Some(b"mode=0")),
        ("rules", None),
        ("hooks", Some(b"")),
    ];
    let after: Snapshot = &[
        ("rules", Some(b"")),
        ("settings", Some(b"mode=1")),
        ("extra", None),
    ];
    // Settings drift overrides even an otherwise successful synthetic run.
    let outcome = |modified: bool| {
        Run {
            pid: Some(0),
            exit: Some(0),
            initialized: true,
            result_ok: Some(true),
            problem: modified.then_some("settings_changed"),
            ..Run::default()
        }
        .classify(false, None, false)
        .map(|d| d.outcome)
    };
    let delta = changed(before, after);
    let stable = changed(before, before).is_empty();
    let unchanged = outcome(!stable);
    let modified = outcome(!delta.is_empty());
    let ok = stable
        && delta == ["settings", "rules", "hooks", "extra"]
        && unchanged == Some(Outcome::Succeeded)
        && modified == Some(Outcome::HarnessDrift);
    (
        ok,
        json!({"scope":"in_memory","stable":stable,"changed":delta,
            "unchanged_outcome":unchanged,"changed_outcome":modified}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_order_is_irrelevant_and_missing_empty_and_removed_are_distinct() {
        let a: Snapshot = &[("empty", Some(b"")), ("missing", None)];
        assert!(changed(a, &[a[1], a[0]]).is_empty());
        assert_eq!(
            changed(a, &[("empty", None), ("new", None)]),
            ["empty", "missing", "new"]
        );
        assert_eq!(changed(a, &[("missing", Some(b"")), a[0]]), ["missing"]);
    }
}
