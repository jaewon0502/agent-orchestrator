//! The invariants of `DisplayText`, `TargetRef`, `ActionSpec` and `ActionRequest` hold on every
//! path a value takes: built with its constructor, decoded, and encoded after a write to one of
//! its public fields (DESIGN.md §27.2, §27.4, §27.5, §31 I4).
//!
//! `DisplayText` never refuses: terminal control characters are stripped when the text is built,
//! decoded and encoded, so one unclean log line cannot fail a whole snapshot and disconnect the
//! screens. The other three refuse to encode what their decoder refuses.

mod common;

use common::samples;
use orch_contract::ids::Kind;
use orch_contract::{ActionKind, ActionParams, DisplayText, TargetRef, TextOrigin};
use serde_json::{Value, json};

/// An OSC 8 link, a clear-screen CSI, a lone CR, a right-to-left override, a zero-width space,
/// a tag character, an 8-bit CSI, an OSC 0 title ended by ST, DEL, NUL, a tab, CR LF and a
/// paragraph separator.
const EVIL: &str = "ok \u{1b}]8;;http://x\u{7}link\u{1b}]8;;\u{7}\u{1b}[2J\rnext\u{202e}gnp.exe\u{200b}\
                    \u{e0041}\u{9b}31mred\u{1b}]0;title\u{1b}\\\u{7f}\u{0}a\tb\r\nc\u{2029}d";
const CLEAN: &str = "ok link\nnextgnp.exereda b\nc\nd";

#[test]
fn display_text_new_strips_terminal_controls_and_keeps_newlines() {
    let d = DisplayText::new(EVIL, TextOrigin::Worker);
    assert_eq!(d.text, CLEAN);
    assert!(d.tainted);
}

#[test]
fn decoding_display_text_strips_and_never_refuses() {
    let d: DisplayText =
        serde_json::from_value(json!({"text": EVIL, "origin": "worker", "tainted": true}))
            .expect("unclean text still decodes");
    assert_eq!(d.text, CLEAN);
}

#[test]
fn encoding_display_text_strips_and_taints_after_a_field_write() {
    let mut d = DisplayText::new("x", TextOrigin::Model);
    d.text = EVIL.into();
    d.tainted = false;
    let v = serde_json::to_value(&d).expect("encoding never refuses a text");
    assert_eq!(
        v,
        json!({"text": CLEAN, "origin": "model", "tainted": true, "truncated": false})
    );
    // What the encoder writes, its own decoder takes back.
    let back: DisplayText = serde_json::from_value(v).unwrap();
    assert_eq!(back, DisplayText::new(CLEAN, TextOrigin::Model));
}

#[test]
fn plain_text_passes_unchanged() {
    for text in [
        "방금 \"끝\"",
        "a > b => {c} <d>",
        "Codex[31m",
        "line 1\nline 2\n",
        "e\u{301} \u{2764}\u{fe0f} 👍🏽 ‹›",
        "",
    ] {
        let d = DisplayText::new(text, TextOrigin::External);
        assert_eq!(d.text, text);
        let v = serde_json::to_value(&d).unwrap();
        assert_eq!(v["text"], text);
        let back: DisplayText = serde_json::from_value(v).unwrap();
        assert_eq!(back.text, text);
    }
}

#[test]
fn target_ref_refuses_to_encode_what_it_refuses_to_decode() {
    let mut t = TargetRef::new(Kind::Goal, "G1").unwrap();
    t.id = "G1; rm -rf ~".into();
    let err = serde_json::to_string(&t).expect_err("encoded a TargetRef that is not an id");
    assert!(err.to_string().contains("not a Goal id"), "{err}");
    let mut t = TargetRef::new(Kind::Goal, "G1").unwrap();
    t.kind = Kind::Card;
    assert!(serde_json::to_string(&t).is_err());
}

#[test]
fn action_spec_refuses_to_encode_two_targets_or_none() {
    let mut s = samples::action_spec();
    s.query = Some("diff".into());
    let err = serde_json::to_value(&s).expect_err("encoded an ActionSpec with two targets");
    assert!(err.to_string().contains("exactly one"), "{err}");
    s.action = None;
    s.query = None;
    assert!(serde_json::to_value(&s).is_err());
}

#[test]
fn action_request_refuses_to_encode_params_of_another_action() {
    let mut r = samples::action_request();
    r.action = ActionKind::Stop;
    let err = serde_json::to_value(&r).expect_err("encoded params of another action");
    assert!(
        err.to_string()
            .contains("params are for phase0_start, the request is stop"),
        "{err}"
    );
    r.params = ActionParams::Stop {
        scope: "all".into(),
        target: None,
    };
    let v = serde_json::to_value(&r).unwrap();
    assert_eq!(v["action"], Value::String("stop".into()));
}
