//! Screen 5 after the finish: the checks come from the briefing alone, which is read again with a
//! new connection and after a landing, and a landing changes nothing of what they say
//! (DESIGN.md §25.6).
#[path = "support/operate.rs"]
mod rig;

use orch_contract::ActionKind;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::sync::atomic::Ordering::SeqCst;

/// The script ends with the briefing before this time.
const FINISHED: f64 = 35.0;
/// The page writes each as it is: no language has a word for the first.
const CHECKS: [&str; 3] = ["own_check", "full_test:pytest@api", "full_test:vitest@web"];
/// The commit that the landing took: canonical main had moved on since the finish.
const LANDED: &str = "77aa001";

fn finished() -> Value {
    let mut data = scenario("s5_landing_branch");
    data["queries"]["briefing"]["trusted_base"]["checks"] = json!(CHECKS);
    data
}

fn page(data: &Value) -> Rig {
    let mut r = Rig::start(data, FINISHED, OPERATE);
    r.size = (120, 120);
    r.key('g');
    r.until_shown(ko(T::Results));
    r.settle();
    r
}

fn asked(r: &Rig) -> usize {
    let lookups = r.wire.lookups.lock().unwrap();
    lookups.iter().filter(|name| *name == "briefing").count()
}

/// The value of the only line that names the checks.
fn checks(shown: &str) -> String {
    let head = format!("  {}  ", ko(T::Checks));
    let lines: Vec<_> = shown.lines().filter(|l| l.contains(&head)).collect();
    assert_eq!(lines.len(), 1, "{shown}");
    lines[0].split(&head).nth(1).unwrap().trim().to_owned()
}

fn reconnect(r: &mut Rig) {
    r.wire.down.store(true, SeqCst);
    r.until("the loss", |r| !r.screen.connected());
    r.wire.down.store(false, SeqCst);
    r.until("the connection", |r| r.screen.connected());
    r.settle();
}

/// The landing chosen, asked about and said yes to. The engine has the new briefing only when the
/// yes goes out: opening the menu and the question each may read the old one again. Returns how
/// often the page had asked for it by then.
fn land(r: &mut Rig, after: Value) -> usize {
    r.key('2');
    r.until_shown(ko(T::PickLanding));
    r.settle();
    r.key('1');
    r.until_shown(ko(T::KeysDialog));
    r.settle();
    let mut answers = r.wire.answers.lock().unwrap();
    answers.insert("briefing".into(), after);
    drop(answers);
    let before = asked(r);
    r.enter();
    r.until("the answer", |r| r.sent().len() == 2);
    before
}

#[test]
fn a_new_connection_reads_the_checks_again() {
    let mut r = page(&finished());
    assert_eq!(checks(&r.draw()), CHECKS.join(", "));
    let before = asked(&r);
    // What the engine keeps is what is shown, not what the screen remembers.
    let mut kept = finished()["queries"]["briefing"].clone();
    kept["trusted_base"]["checks"] = json!(CHECKS[..2]);
    r.wire
        .answers
        .lock()
        .unwrap()
        .insert("briefing".into(), kept);
    reconnect(&mut r);
    assert!(asked(&r) > before);
    assert_eq!(checks(&r.draw()), CHECKS[..2].join(", "));
    assert!(r.none_sent());
}

/// The engine writes only the landing into the briefing again. The proofs keep the commit they
/// ran on, so the page does not give them the landed one.
#[test]
fn a_landing_leaves_the_checks_and_the_commit_of_the_proofs_as_they_were() {
    let data = finished();
    let proved = data["queries"]["briefing"]["proof"]["sha"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(proved, LANDED);
    let mut r = page(&data);
    let mut after = data["queries"]["briefing"].clone();
    after["landing"] = json!({"target": "branch", "state": "landed", "ref": "orch/G3",
        "sha_short": LANDED, "at": 1_765_400_050.0});
    let before = land(&mut r, after);
    r.until("the page after it", |r| !r.screen.busy());
    r.until_shown(ko(T::Results));
    r.settle();
    assert!(asked(&r) > before);
    let shown = r.draw();
    assert_eq!(checks(&shown), CHECKS.join(", "));
    let proofs = shown.split(ko(T::Results)).next().unwrap();
    assert!(
        proofs.contains(&proved) && !proofs.contains(LANDED),
        "{shown}"
    );
    assert_eq!(r.kinds(), [ActionKind::LandingApply, ActionKind::Confirm]);
}
