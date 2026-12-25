//! The cards of a plan and a held card, changed in the person's own editor (DESIGN.md §25.4,
//! §25.5).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionKind, ActionParams as P, ActionRequest, GoalPhase, ids::Kind};
use orch_tui::{i18n::ScreenText as T, maedeup::operate::Job};
use rig::*;
use serde_json::{Value, json};

const CARD: &str = "C00012";
const TEXT: &str = "{\"title\": \"old\"}\n";

fn spec(card: Option<&str>, text: &str, hash: &str) -> Value {
    json!({"goal_id": "G1", "card_id": card, "cards_json": text, "hash": hash})
}

fn answer(r: &Rig, spec: Value) {
    let mut answers = r.wire.answers.lock().unwrap();
    answers.insert("card_spec".into(), spec);
}

/// The names and texts that the editor is given after this key.
fn opened(r: &mut Rig, key: char) -> Vec<(String, String)> {
    r.settle();
    r.key(key);
    for _ in 0..2000 {
        r.now += std::time::Duration::from_millis(50);
        r.draw();
        if let Some(job) = r.screen.take_edit() {
            // The terminal is lent once.
            assert!(r.screen.take_edit().is_none());
            let Job::Files(files) = job else {
                panic!("no files")
            };
            return files;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!("nothing to edit: {:?}\n{}", r.screen.notice(), r.draw());
}

fn save(r: &mut Rig, texts: &[&str]) {
    let texts = texts.iter().map(|&text| text.to_owned()).collect();
    r.screen.edited(Ok(Some(texts)), r.now);
}

/// The diagnosis of the held card C00012.
fn hold(responses: Option<Value>) -> Rig {
    let mut data = scenario("hold_blocked");
    if let Some(responses) = responses {
        data["responses"] = responses;
    }
    let mut r = Rig::start(&data, 16.0, OPERATE);
    answer(&r, spec(Some(CARD), TEXT, "h1"));
    r.enter();
    r.until_shown(ko(T::Tries));
    r.settle();
    r
}

fn replaces(sent: &ActionRequest, text: &str, hash: &str) {
    let params = P::HoldEditCard {
        card_id: CARD.into(),
        card_json: text.into(),
        base_hash: Some(hash.into()),
    };
    assert_eq!(sent.params, params);
    // It is about the row whose diagnosis was read.
    assert_eq!(sent.item_id, Some(format!("unhold:{CARD}")));
    let target = sent.target.as_ref().unwrap();
    assert_eq!((target.kind, target.id.as_str()), (Kind::Card, CARD));
}

#[test]
fn a_plan_goes_to_the_editor_and_back_with_its_hash() {
    let mut r = Rig::load("s3_plan_facts", 10.0);
    let given = scenario("s3_plan_facts")["queries"]["card_spec"].clone();
    let files = opened(&mut r, 'ㅍ');
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].0, "cards.json");
    assert_eq!(given["cards_json"], files[0].1);

    // Neither an unchanged file nor broken JSON sends anything.
    save(&mut r, &[&files[0].1]);
    assert_eq!(r.screen.notice(), Some(T::NothingEdited));

    let mine = files[0]
        .1
        .replace("마감일 순 정렬", "마감일이 가까운 것부터 정렬");
    opened(&mut r, 'v');
    save(&mut r, &[mine.trim_end().trim_end_matches(']')]);
    assert_eq!(r.screen.notice(), Some(T::CardsNotJson));
    assert!(r.none_sent());
    assert!(r.draw().contains(ko(T::CardsKept)));

    // The broken text opens again to be corrected.
    let files = opened(&mut r, 'v');
    assert!(files[0].1.contains("가까운") && !files[0].1.ends_with(']'));
    save(&mut r, &[&mine]);
    r.idle();
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    let hash = given["hash"].as_str().map(str::to_owned);
    assert_eq!(
        sent[0].params,
        P::LaunchReplaceCards {
            cards_json: mine,
            base_hash: hash
        }
    );
    assert!(!r.draw().contains(ko(T::CardsKept)));
}

#[test]
fn the_countdown_of_a_plan_stops_before_its_cards_open() {
    let mut r = Rig::load("s3_launch_hold", 11.0);
    answer(&r, spec(None, "[]", "h1"));
    r.settle();
    assert!(r.draw().contains(ko(T::AutoLaunch)), "{}", r.draw());
    let files = opened(&mut r, 'v');
    assert_eq!(files[0].1, "[]");
    assert_eq!(r.kinds(), [ActionKind::LaunchHold]);
    assert!(!r.draw().contains(ko(T::AutoLaunch)));
}

#[test]
fn a_plan_that_failed_offers_its_cards_too() {
    let mut r = Rig::load("s3_plan_failed", 41.0);
    answer(&r, spec(None, "[]", "h1"));
    let shown = r.draw();
    assert!(!shown.contains(ko(T::Unsupported)), "{shown}");
    opened(&mut r, '3');
    save(&mut r, &["[{}]"]);
    r.until("the new plan", |r| r.phase() == GoalPhase::Launching);
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    assert!(
        matches!(&sent[0].params, P::LaunchReplaceCards { cards_json, base_hash }
        if cards_json == "[{}]" && base_hash.as_deref() == Some("h1"))
    );
}

#[test]
fn a_held_card_goes_back_after_the_engine_asked() {
    let mut r = hold(None);
    let files = opened(&mut r, 'v');
    assert_eq!(files, [(format!("{CARD}.json"), TEXT.to_owned())]);
    let mine = "{\"title\": \"new\"}\n";
    save(&mut r, &[mine]);
    r.until_shown(ko(T::KeysDialog));
    r.settle();
    replaces(&r.sent()[0], mine, "h1");
    // Until the person said yes the text is only here.
    r.press(KeyCode::Esc);
    r.question_gone();
    r.idle();
    assert!(r.draw().contains(ko(T::CardsKept)), "{}", r.draw());
    assert_eq!(opened(&mut r, 'v')[0].1, mine);

    let mut responses = scenario("hold_blocked")["responses"].clone();
    responses.as_array_mut().unwrap().push(json!({
        "match": {"action": "confirm", "params": {"challenge_id": "ch-2"}},
        "response": {"request_id": "", "status": "done"}
    }));
    let mut r = hold(Some(responses));
    opened(&mut r, 'v');
    save(&mut r, &[mine]);
    r.until_shown(ko(T::KeysDialog));
    r.settle();
    r.enter();
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::HoldEditCard, ActionKind::Confirm]);
    assert!(!r.draw().contains(ko(T::CardsKept)), "{}", r.draw());
}

#[test]
fn a_card_that_changed_meanwhile_opens_beside_the_persons_text() {
    let stale = json!({"match": {"action": "hold_edit_card"},
        "response": {"request_id": "", "status": "stale"}});
    let mut r = hold(Some(json!([stale, stale])));
    opened(&mut r, 'v');
    save(&mut r, &["{\"title\": \"mine\"}"]);
    r.idle();
    assert_eq!(r.screen.notice(), Some(T::Stale));
    answer(&r, spec(Some(CARD), "{\"title\": \"theirs\"}", "h2"));
    let files = opened(&mut r, 'v');
    let names: Vec<_> = files.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["C00012.json", "my-C00012-1.json"]);
    assert!(files[0].1.contains("theirs") && files[1].1.contains("mine"));
    save(&mut r, &["{\"title\": \"both\"}", &files[1].1]);
    r.idle();
    replaces(&r.sent()[1], "{\"title\": \"both\"}", "h2");
}

#[test]
fn a_refused_card_says_why_and_keeps_the_text() {
    let mut refused = scenario("s1_violations")["responses"][0]["response"].clone();
    refused["request_id"] = json!("");
    let mut r = hold(Some(
        json!([{"match": {"action": "hold_edit_card"}, "response": refused}]),
    ));
    opened(&mut r, 'v');
    save(&mut r, &["{}"]);
    r.idle();
    assert_eq!(r.screen.notice(), Some(T::Rejected));
    let shown = r.draw();
    assert!(shown.contains(ko(T::Violations)) && shown.contains(ko(T::CardsKept)));
}

#[test]
fn cards_that_were_not_given_out_open_nothing() {
    let mut r = hold(None);
    // Another card than the one asked for.
    answer(&r, spec(Some("C00013"), TEXT, "h1"));
    r.key('v');
    r.until("the answer", |r| r.screen.notice() == Some(T::CardsUnread));
    assert!(r.screen.take_edit().is_none());

    // Neither does a page that the person left.
    answer(&r, spec(Some(CARD), TEXT, "h1"));
    r.settle();
    r.key('v');
    r.press(KeyCode::Esc);
    r.settle();
    r.settle();
    r.until("the lookup", |r| {
        r.wire
            .lookups
            .lock()
            .unwrap()
            .iter()
            .filter(|l| *l == "card_spec")
            .count()
            == 2
    });
    r.settle();
    assert!(r.screen.take_edit().is_none());
    assert!(r.none_sent());
}
