//! From one screen to another on one connection: a key acts on the goal that is drawn, never on
//! the one that was left or lost, and one goal goes from its sentence to its landing
//! (DESIGN.md §25.1 to §25.6, §26.11).
//!
//! The Mock's scenarios show one goal, or one stage of it, so these cases join them here. They
//! prove what the screen sends, where and how often, not that an engine behaves like this.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use orch_contract::{ActionKind, ActionParams as P, ActionRequest, GoalPhase};
use orch_mock::MockEngine;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::sync::{Arc, atomic::Ordering::SeqCst};

/// A running goal whose card C00012 is held, and a finished one that waits to be landed.
const HELD: &str = "G1";
const DONE: &str = "G3";
/// When a change scripted by a test happens, in seconds from the start.
const LATER: f64 = 5.0;

/// What a person does here that spans more than one key.
trait Walk {
    fn go_to(&mut self, goal: &str);
    fn arrive(&mut self, goal: &str);
    fn diagnose(&mut self);
    fn landing_menu(&mut self);
    fn asked(&mut self);
    fn ready(&mut self);
    fn reconnect_after(&mut self, seconds: f64);
}

impl Walk for Rig {
    /// Go to the other goal and leave its page standing.
    fn go_to(&mut self, goal: &str) {
        self.press(KeyCode::Tab);
        self.arrive(goal);
    }

    fn arrive(&mut self, goal: &str) {
        assert_eq!(self.screen.open_goal(), Some(goal));
        let title = if goal == HELD {
            T::DecideNow
        } else {
            T::Results
        };
        self.until_shown(ko(title));
        self.settle();
    }

    fn diagnose(&mut self) {
        self.enter();
        self.until_shown(ko(T::Tries));
        self.settle();
    }

    /// Open the menu of landing places on the finished goal.
    fn landing_menu(&mut self) {
        self.key('2');
        self.until_shown(ko(T::PickLanding));
        self.ready();
    }

    /// The engine's own question is on the screen and was there long enough.
    fn asked(&mut self) {
        self.until_shown(ko(T::KeysDialog));
        self.settle();
    }

    /// The page's own lookup is back too: until then a key only says that the page is loading.
    fn ready(&mut self) {
        let polls = self.wire.polls.load(SeqCst);
        self.until("the lookup", |r| r.wire.polls.load(SeqCst) > polls + 2);
        self.settle();
    }

    /// The connection goes away, `seconds` pass in the engine, and it comes back.
    fn reconnect_after(&mut self, seconds: f64) {
        self.wire.down.store(true, SeqCst);
        self.until("a loss", |r| !r.screen.connected());
        self.advance(seconds);
        self.wire.down.store(false, SeqCst);
        self.until("a new connection", |r| r.screen.connected());
    }
}

/// Both goals on one connection. The held one opens by itself.
fn both(data: &Value) -> Rig {
    let mut r = Rig::start(data, 0.0, OPERATE);
    r.size = (100, 70);
    r.arrive(HELD);
    r
}

/// `hold_blocked` once its card is held, together with the goal of `s5_landing_branch`.
fn two_goals() -> Value {
    let mut data = scenario("hold_blocked");
    let mut mock = MockEngine::from_json(&data.to_string()).unwrap();
    mock.advance(16.0).unwrap();
    let mut snapshot = serde_json::to_value(mock.state()).unwrap();
    // Both scenarios number their cards from the same start.
    let text = scenario("s5_landing_branch").to_string();
    let done: Value = serde_json::from_str(&text.replace("\"C000", "\"C001")).unwrap();
    let extend = |to: &mut Value, from: &Value| {
        let from = from.as_array().unwrap().clone();
        to.as_array_mut().unwrap().extend(from);
    };
    for list in ["goals", "cards"] {
        extend(&mut snapshot[list], &done["snapshot"][list]);
    }
    extend(
        &mut snapshot["todo"]["fyi"],
        &done["snapshot"]["todo"]["fyi"],
    );
    extend(&mut data["responses"], &done["responses"]);
    let queries = done["queries"].as_object().unwrap().clone();
    data["queries"].as_object_mut().unwrap().extend(queries);
    snapshot["unread_briefings"] = done["snapshot"]["unread_briefings"].clone();
    data["snapshot"] = snapshot;
    data["script"] = json!([]);
    data
}

fn item(data: &Value, id: &str) -> Value {
    let todo = &data["snapshot"]["todo"];
    let lists = ["decide_now", "fyi"].map(|list| todo[list].as_array().unwrap());
    let mut rows = lists.into_iter().flatten();
    rows.find(|i| i["item_id"] == id).unwrap().clone()
}

/// The row gets a new version, or goes away, while nobody is connected.
fn changed_later(id: &str, gone: bool) -> Value {
    let mut data = two_goals();
    let event = if gone {
        json!({"kind": "todo_removed", "item_id": id})
    } else {
        let mut newer = item(&data, id);
        newer["version"] = json!(2);
        json!({"kind": "todo_upsert", "item": newer})
    };
    data["script"] = json!([{"after_s": LATER, "event": event}]);
    data
}

fn skip(r: &ActionRequest) -> bool {
    matches!(&r.params, P::HoldSkipCard { card_id } if card_id == "C00012")
}

fn land(r: &ActionRequest) -> bool {
    matches!(&r.params, P::LandingApply { goal_id, .. } if goal_id == DONE)
}

#[test]
fn a_key_never_reaches_the_hold_of_the_goal_that_was_left() {
    let mut r = both(&two_goals());
    r.diagnose();
    // At once, before the other goal could be read: the engine answers no lookup meanwhile.
    let engine = Arc::clone(&r.mock);
    let silent = engine.lock().unwrap();
    r.press(KeyCode::Tab);
    r.key('3');
    r.draw();
    r.key('3');
    drop(silent);
    assert!(r.sent().is_empty());
    r.arrive(DONE);
    // The same key has a meaning here: the follow-up of the goal on the screen.
    r.key('3');
    r.settle();
    assert!(r.draw().contains(ko(T::AskGoal)));
    assert!(r.sent().is_empty());
    r.press(KeyCode::Esc);
    assert_eq!(r.screen.open_goal(), Some(DONE));

    // Back on the first goal its diagnosis is closed, and is read again before it is answered.
    r.go_to(HELD);
    r.key('3');
    r.settle();
    assert!(r.sent().is_empty());
    r.diagnose();
    r.key('3');
    r.asked();
    let sent = r.sent();
    assert!(sent.len() == 1 && skip(&sent[0]), "{sent:?}");
}

#[test]
fn a_key_never_lands_the_goal_that_was_left() {
    for back in [KeyCode::Tab, KeyCode::BackTab] {
        let mut r = both(&two_goals());
        r.go_to(DONE);
        r.landing_menu();
        r.press(back);
        r.key('1');
        r.arrive(HELD);
        r.key('1');
        r.settle();
        assert!(r.sent().is_empty(), "{:?}", r.sent());

        // The menu does not wait open either: `1` on the page only shows the changes.
        r.go_to(DONE);
        r.key('1');
        r.settle();
        assert!(r.sent().is_empty());
        r.press(KeyCode::Esc);
        r.arrive(DONE);
        r.landing_menu();
        r.key('1');
        r.asked();
        let sent = r.sent();
        assert!(sent.len() == 1 && land(&sent[0]), "{sent:?}");
    }
}

#[test]
fn the_engines_question_keeps_the_screen_until_it_is_answered() {
    let mut r = both(&two_goals());
    r.go_to(DONE);
    r.landing_menu();
    r.key('1');
    r.asked();
    // Enter must confirm the question that is drawn, so nothing may move the page below it.
    r.press(KeyCode::Tab);
    r.key('3');
    r.settle();
    assert_eq!(r.screen.open_goal(), Some(DONE));
    assert!(r.draw().contains(ko(T::KeysDialog)));
    r.enter();
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::LandingApply, ActionKind::Confirm]);
    // The answered question does not come back on the other goal.
    r.go_to(HELD);
    r.enter();
    r.settle();
    assert_eq!(r.sent().len(), 2);
}

#[test]
fn a_hold_that_changed_while_offline_gets_no_old_answer() {
    for gone in [false, true] {
        let mut r = both(&changed_later("unhold:C00012", gone));
        r.diagnose();
        r.reconnect_after(LATER);
        // The keys of the lost page, at once and again when the new state is drawn.
        r.key('3');
        r.draw();
        r.key('3');
        assert!(r.sent().is_empty(), "gone {gone}: {:?}", r.sent());
        r.ready();
        r.key('3');
        r.settle();
        r.settle();
        let sent = r.sent();
        if gone {
            assert!(sent.is_empty(), "{sent:?}");
        } else {
            // Read again, the new version is answered, and once.
            assert!(sent.len() == 1 && skip(&sent[0]), "{sent:?}");
            assert_eq!(sent[0].expect.item_version, Some(2));
        }
    }
}

#[test]
fn a_landing_that_changed_while_offline_gets_no_old_choice() {
    for gone in [false, true] {
        let mut r = both(&changed_later("landing_pending:G3", gone));
        r.go_to(DONE);
        r.landing_menu();
        r.reconnect_after(LATER);
        r.key('1');
        r.draw();
        r.key('1');
        assert!(r.sent().is_empty(), "gone {gone}: {:?}", r.sent());
        r.ready();
        r.key('1');
        r.settle();
        r.settle();
        let sent = r.sent();
        if gone {
            assert!(sent.is_empty(), "{sent:?}");
        } else {
            assert!(sent.len() == 1 && land(&sent[0]), "{sent:?}");
            assert_eq!(sent[0].expect.item_version, Some(2));
        }
    }
}

#[test]
fn a_question_asked_before_the_loss_is_not_confirmed_after_it() {
    let mut r = both(&two_goals());
    r.go_to(DONE);
    r.landing_menu();
    r.key('1');
    r.asked();
    r.reconnect_after(LATER);
    r.enter();
    r.ready();
    r.enter();
    r.settle();
    r.settle();
    assert_eq!(r.kinds(), [ActionKind::LandingApply]);
    assert!(!r.draw().contains(ko(T::KeysDialog)));
}

#[test]
fn the_stop_key_works_once_on_every_page() {
    type Way = fn(&mut Rig);
    let ways: [(&str, Way, &[ActionKind]); 6] = [
        ("home", |r| r.press(KeyCode::Esc), &[]),
        ("running", |_| (), &[]),
        ("diagnosis", |r| r.diagnose(), &[]),
        ("finished", |r| r.go_to(DONE), &[]),
        (
            "menu",
            |r| {
                r.go_to(DONE);
                r.landing_menu();
            },
            &[],
        ),
        (
            "question",
            |r| {
                r.go_to(DONE);
                r.landing_menu();
                r.key('1');
                r.asked();
            },
            &[ActionKind::LandingApply],
        ),
    ];
    for (name, walk, before) in ways {
        let mut data = two_goals();
        data["responses"].as_array_mut().unwrap().push(json!({
            "match": {"action": "stop"}, "response": {"request_id": "", "status": "done"}
        }));
        let mut r = both(&data);
        walk(&mut r);
        assert_eq!(r.kinds(), before, "{name}");
        r.key('!');
        r.key('!');
        r.until("the stop", |r| r.screen.notice() == Some(T::StopDone));
        // A question that was open is not answered by a later Enter.
        r.settle();
        if name == "question" {
            r.enter();
            r.settle();
            r.settle();
        }
        let sent = r.sent();
        assert_eq!(sent.len(), before.len() + 1, "{name}: {sent:?}");
        let last = &sent[before.len()].params;
        let all = matches!(last, P::Stop { scope, target: None } if scope == "all");
        assert!(all, "{name}: {last:?}");
    }
}

/// The home asks both pages which rows they answer, so only the two together show this.
#[test]
fn the_home_counts_the_rows_of_both_pages_as_decisions() {
    let mut data = two_goals();
    let rows = ["unhold:C00012", "landing_pending:G3"].map(|id| item(&data, id));
    let todo = &mut data["snapshot"]["todo"];
    todo["decide_now"] = json!(rows);
    let fyi = todo["fyi"].as_array_mut().unwrap();
    fyi.retain(|i| i["item_id"] != "landing_pending:G3");
    let home = |data: &Value| {
        let mut r = Rig::start(data, 0.0, OPERATE);
        if r.screen.open_goal().is_some() {
            r.press(KeyCode::Esc);
        } else {
            // Past the welcome page.
            r.enter();
        }
        // The terminal loop hands the home its rows.
        let snapshot = r.mock.lock().unwrap().state().clone();
        r.screen.home_mut().refresh(Some(&snapshot));
        r.settle();
        assert!(r.none_sent());
        r.draw().replace(' ', "")
    };
    let shown = home(&data);
    assert!(shown.contains("결정2건"), "{shown}");
    assert!(!shown.contains("볼수만있"), "{shown}");
    // A hold that offers no action has no key on its page either.
    data["snapshot"]["todo"]["decide_now"][0]["actions"] = json!([]);
    let shown = home(&data);
    assert!(shown.contains("결정1건·볼수만있음1건"), "{shown}");
}

#[test]
fn q_asks_on_every_page_and_sends_nothing() {
    let ways: [fn(&mut Rig); 4] = [
        |_| (),
        |r| r.diagnose(),
        |r| r.go_to(DONE),
        |r| {
            r.go_to(DONE);
            r.landing_menu();
        },
    ];
    for walk in ways {
        let mut r = both(&two_goals());
        walk(&mut r);
        let q = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
        assert!(!r.screen.handle(Event::Key(q), r.now));
        assert!(r.draw().contains(ko(T::ExitTitle)));
        assert!(r.none_sent());
    }
}

/// The stages of one goal, joined: each scenario's own rows and answers, and between them only
/// the step to the next phase. The clock of the test plays them.
fn one_goal() -> Value {
    let list = |v: &Value| v.as_array().unwrap().clone();
    let mut data = scenario("s0_plain_folder");
    data["queries"]["folder"]["kind"] = json!("git");
    let blueprint = scenario("s1_web");
    let hold = scenario("hold_three_strikes");
    let text = scenario("s5_landing_branch").to_string();
    let done: Value = serde_json::from_str(&text.replace(DONE, HELD)).unwrap();

    let drawn = blueprint["script"][0]["event"].clone();
    let started = data["responses"][0]["events"].as_array_mut().unwrap();
    started.push(drawn);
    let phase = |to: &str, prev: &str| json!({"kind": "goal_phase", "goal_id": HELD, "phase": to, "prev": prev});

    let mut script = Vec::new();
    let mut at = |after_s: f64, event: Value| {
        script.push(json!({"after_s": after_s, "event": event}));
    };
    at(100.0, phase("running", "preparing"));
    let goal = hold["snapshot"]["goals"][0].clone();
    at(100.0, json!({"kind": "goal_upsert", "goal": goal}));
    for card in list(&hold["snapshot"]["cards"]) {
        at(100.0, json!({"kind": "card_upsert", "card": card}));
    }
    for step in list(&hold["script"]) {
        at(100.0, step["event"].clone());
    }
    at(200.0, phase("briefing", "running"));
    let goal = done["snapshot"]["goals"][0].clone();
    at(200.0, json!({"kind": "goal_upsert", "goal": goal}));
    for item in list(&done["snapshot"]["todo"]["fyi"]) {
        at(200.0, json!({"kind": "todo_upsert", "item": item}));
    }
    data["script"] = json!(script);

    let mut later = list(&blueprint["responses"]);
    later.extend(list(&hold["responses"]));
    later.extend(list(&done["responses"]));
    for response in &mut later {
        // The stages come later than in their own scenarios.
        if let Some(challenge) = response["response"].get_mut("challenge") {
            challenge["expires_at"] = json!(data["snapshot"]["at"].as_f64().unwrap() + 1000.0);
        }
    }
    data["responses"].as_array_mut().unwrap().extend(later);
    for stage in [&hold, &done] {
        let queries = stage["queries"].as_object().unwrap().clone();
        data["queries"].as_object_mut().unwrap().extend(queries);
    }
    data
}

#[test]
fn one_goal_goes_from_a_sentence_to_its_landing_on_one_connection() {
    let mut r = Rig::start(&one_goal(), 0.0, OPERATE);
    r.size = (100, 70);
    r.key('/');
    for c in "맛집 지도".chars() {
        r.key(c);
    }
    r.ready();
    r.enter();
    r.until("the goal", |r| r.screen.open_goal() == Some(HELD));
    r.until_shown("v1");
    r.idle();
    assert_eq!(r.phase(), GoalPhase::Blueprint);
    r.enter();
    r.idle();
    assert_eq!(r.phase(), GoalPhase::Preparing);

    r.advance(100.0);
    r.arrive(HELD);
    r.diagnose();
    r.key('1');
    r.settle();
    for c in "401로 답하기".chars() {
        r.key(c);
    }
    r.settle();
    r.enter();
    r.asked();
    r.enter();
    r.idle();

    r.advance(100.0);
    r.until_shown(ko(T::Results));
    r.settle();
    r.landing_menu();
    r.key('1');
    r.asked();
    r.enter();
    r.idle();
    assert_eq!(r.phase(), GoalPhase::Landed);
    // Nothing is left to answer.
    r.enter();
    r.settle();

    let sent = r.sent();
    assert_eq!(
        r.kinds(),
        [
            ActionKind::Phase0Start,
            ActionKind::BlueprintConfirm,
            ActionKind::HoldRetryHint,
            ActionKind::Confirm,
            ActionKind::LandingApply,
            ActionKind::Confirm,
        ]
    );
    // Each names what was drawn at that stage.
    assert_eq!(sent[1].expect.blueprint.as_ref().unwrap().version, 1);
    assert_eq!(sent[2].item_id.as_deref(), Some("unhold:C00014"));
    assert_eq!(sent[4].item_id.as_deref(), Some("landing_pending:G1"));
    let confirms = |r: &ActionRequest, id: &str| matches!(&r.params, P::Confirm { challenge_id } if challenge_id == id);
    assert!(confirms(&sent[3], "ch-2") && confirms(&sent[5], "ch-land-1"));
}
