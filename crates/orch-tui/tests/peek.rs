//! Read-only Live Peek on both attempts of the official arena card.
use orch_client::{ClientError, EngineClient};
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionResponse, DisplayText, Expect, Snapshot,
    TextOrigin, UxEvent,
};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkError};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const CARD: &str = "C00011";
const A: &str = "A00021";
const B: &str = "A00022";
const SECOND: Duration = Duration::from_secs(1);

// Record the cursor and page. The scenario engine's static query map ignores arguments.
struct Client {
    mock: MockEngine,
    calls: Vec<(String, Value)>,
    reply: Value,
}

impl EngineClient for Client {
    fn hello(&mut self) -> Result<String, ClientError> {
        self.mock.hello()
    }
    fn snapshot(&mut self) -> Result<Snapshot, ClientError> {
        self.mock.snapshot()
    }
    fn events(&mut self, seq: i64) -> Result<Vec<UxEvent>, ClientError> {
        self.mock.events(seq)
    }
    fn act(&mut self, _: &ActionRequest) -> Result<ActionResponse, ClientError> {
        panic!("reading logs must never send an action")
    }
    fn query(&mut self, name: &str, args: &Value) -> Result<Value, ClientError> {
        self.calls.push((name.into(), args.clone()));
        Ok(self.reply.take())
    }
}

fn connected(reply: Value) -> EngineLink<Client> {
    let mut arena = MockEngine::load("s3_arena").unwrap();
    arena.play_to_end().unwrap();
    arena
        .act(&ActionRequest {
            request_id: "start".into(),
            action: ActionKind::LaunchNow,
            item_id: None,
            target: None,
            params: ActionParams::LaunchNow {},
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        })
        .unwrap();
    let mut changed = arena.state().cards[0].clone();
    changed.attempt_id = Some("A23".into());
    changed.arena_peer = None;
    let data = json!({
        "about": "A new attempt replaces both candidates", "snapshot": arena.state(),
        "script": [{"after_s":1.0,"event":{"kind":"card_upsert","card":changed}}]
    });
    let mock = MockEngine::from_json(&data.to_string()).unwrap();
    let mut link = EngineLink::new(Client {
        mock,
        calls: vec![],
        reply,
    });
    link.connect().unwrap();
    link
}

fn batch(attempt: &str, indices: impl Iterator<Item = i64>, next: i64) -> Value {
    let entries = indices
        .map(|index| {
            json!({
                "index":index, "at":1.0, "kind":"tool", "name":null, "is_error":false,
                "summary": DisplayText::new("stop all", TextOrigin::Worker),
            })
        })
        .collect::<Vec<_>>();
    json!({"attempt_id":attempt,"card_id":CARD,"model":null,"entries":entries,
        "next_index":next,"raw_pages":2})
}

#[test]
fn one_second_ticks_follow_the_server_cursor_and_keep_the_last_200() {
    let start = Instant::now();
    let mut link = connected(batch(A, 0..205, 210));
    let mut peek = link.peek(CARD, A, start).unwrap();
    assert_eq!(peek.view().entries.len(), 200);
    assert_eq!(peek.view().entries[0].index, 5);
    assert!(
        !link
            .poll_peek(&mut peek, start + Duration::from_millis(999))
            .unwrap()
    );
    link.client_mut().reply = batch(A, [204, 207, 210, 211].into_iter(), 211);
    assert!(link.poll_peek(&mut peek, start + SECOND).unwrap());
    link.client_mut().reply = batch(A, 211..212, 211);
    assert!(link.poll_peek(&mut peek, start + SECOND * 2).unwrap());
    let mut empty = batch(A, 0..0, 212);
    empty["raw_pages"] = json!(0);
    link.client_mut().reply = empty;
    assert!(link.poll_peek(&mut peek, start + SECOND * 3).unwrap());
    assert_eq!(link.raw_log(&peek, 0), Err(LinkError::InvalidAction));
    assert_eq!(peek.view().next_index, 212);
    let timeline = &peek.view().entries;
    assert_eq!(timeline.len(), 200);
    assert_eq!(timeline[0].index, 7);
    assert_eq!(timeline[199].index, 211);
    assert!(timeline.is_sorted_by(|a, b| a.index < b.index));
    assert_eq!(
        link.client_mut().calls,
        [0, 210, 211, 211]
            .map(|since| ("peek".into(), json!({"attempt_id":A,"since_index":since})))
    );
}

#[test]
fn only_current_attempts_can_open_and_worker_text_stays_tainted() {
    let mut link = connected(batch(B, 1..2, 1));
    let now = Instant::now();
    for (card, attempt) in [(CARD, "A23"), ("C00012", B), (CARD, "stop all")] {
        assert!(matches!(
            link.peek(card, attempt, now),
            Err(LinkError::InvalidAction)
        ));
    }
    assert!(link.client_mut().calls.is_empty());
    let peek = link.peek(CARD, B, now).unwrap();
    assert!(peek.view().entries[0].summary.tainted);
    for page in [-1, 2, 3] {
        assert_eq!(link.raw_log(&peek, page), Err(LinkError::InvalidAction));
    }
    let line = DisplayText::new("../../untrusted", TextOrigin::Worker);
    link.client_mut().reply = json!({"attempt_id":B, "page":1, "pages":2, "lines":[line]});
    assert_eq!(link.raw_log(&peek, 1).unwrap().lines, [line]);
    assert_eq!(link.client_mut().calls.len(), 2);
    assert_eq!(
        link.client_mut().calls[1],
        ("raw_log".into(), json!({"attempt_id":B,"page":1}))
    );
}

#[test]
fn switching_attempts_or_reconnecting_retires_both_queries_before_the_next_tick() {
    for (id, reconnect) in [(A, false), (B, false), (A, true)] {
        let mut link = connected(batch(id, 0..0, 0));
        let now = Instant::now();
        let mut peek = link.peek(CARD, id, now).unwrap();
        if reconnect {
            link.connect().unwrap();
        } else {
            link.client_mut().mock.play_to_end().unwrap();
            link.poll().unwrap();
        }
        assert_eq!(
            link.poll_peek(&mut peek, now),
            Err(LinkError::InvalidAction)
        );
        assert_eq!(link.raw_log(&peek, 1), Err(LinkError::InvalidAction));
        assert_eq!(link.client_mut().calls.len(), 1);
    }
}

#[test]
fn a_bad_batch_cannot_replace_the_last_good_view() {
    let mut wrong_card = batch(A, 3..4, 4);
    wrong_card["card_id"] = json!("C00012");
    for bad in [
        wrong_card,
        batch(B, 3..4, 4),
        batch(A, 0..0, 1),
        batch(A, 3..5, 3),
        batch(A, [4, 3].into_iter(), 5),
        Value::Null,
    ] {
        let mut link = connected(batch(A, 0..2, 2));
        let now = Instant::now();
        let mut peek = link.peek(CARD, A, now).unwrap();
        link.client_mut().reply = bad;
        assert_eq!(
            link.poll_peek(&mut peek, now + SECOND),
            Err(LinkError::Protocol)
        );
        assert_eq!(peek.view().next_index, 2);
        assert!(link.snapshot().is_none());
    }
}

#[test]
fn the_only_page_is_zero_and_out_of_range_requests_stay_local() {
    let mut view = batch(A, 0..0, 0);
    view["raw_pages"] = json!(1);
    let mut link = connected(view);
    let peek = link.peek(CARD, A, Instant::now()).unwrap();
    assert_eq!(link.raw_log(&peek, 1), Err(LinkError::InvalidAction));
    assert_eq!(link.client_mut().calls.len(), 1);
    link.client_mut().reply = json!({"attempt_id":A,"page":0,"pages":1,"lines":[]});
    assert_eq!(link.raw_log(&peek, 0).unwrap().page, 0);
    assert_eq!(
        link.client_mut().calls[1],
        ("raw_log".into(), json!({"attempt_id":A,"page":0}))
    );
}

#[test]
fn peek_scenario_accepts_page_two_of_three_and_rejects_page_three() {
    let mut mock = MockEngine::load("peek_testing").unwrap();
    mock.play_to_end().unwrap();
    let mut link = EngineLink::new(mock);
    link.connect().unwrap();
    let peek = link.peek("C00012", "A31", Instant::now()).unwrap();
    let count = peek.view().raw_pages;
    assert_eq!(link.raw_log(&peek, count), Err(LinkError::InvalidAction));
    let last = link.raw_log(&peek, count - 1).unwrap();
    assert_eq!((last.page, last.pages), (2, 3));
}

#[test]
fn a_growing_log_can_answer_an_earlier_page_before_the_next_peek() {
    let start = Instant::now();
    let mut link = connected(batch(A, 0..0, 0));
    let mut peek = link.peek(CARD, A, start).unwrap();
    assert_eq!(peek.view().raw_pages, 2);

    // A running attempt gained a page after the last peek (§27.10).
    link.client_mut().reply = json!({"attempt_id":A,"page":1,"pages":3,"lines":[]});
    let page = link.raw_log(&peek, 1).unwrap();
    assert_eq!((page.page, page.pages), (1, 3));
    assert_eq!(link.raw_log(&peek, 2), Err(LinkError::InvalidAction));
    assert_eq!(link.client_mut().calls.len(), 2);

    let mut next = batch(A, 0..0, 0);
    next["raw_pages"] = json!(3);
    link.client_mut().reply = next;
    assert!(link.poll_peek(&mut peek, start + SECOND).unwrap());
    link.client_mut().reply = json!({"attempt_id":A,"page":2,"pages":3,"lines":[]});
    assert_eq!(link.raw_log(&peek, 2).unwrap().page, 2);
    assert_eq!(link.raw_log(&peek, 3), Err(LinkError::InvalidAction));
    assert_eq!(link.client_mut().calls.len(), 4);
}

#[test]
fn a_log_page_must_match_the_requested_attempt_and_page() {
    for (id, page, pages) in [(B, 1, 2), (A, 0, 2), (A, 1, 1), (A, 1, 0)] {
        let mut link = connected(batch(A, 0..0, 0));
        let peek = link.peek(CARD, A, Instant::now()).unwrap();
        link.client_mut().reply = json!({"attempt_id":id,"page":page,"pages":pages,"lines":[]});
        assert_eq!(link.raw_log(&peek, 1), Err(LinkError::Protocol));
        assert!(link.snapshot().is_none());
    }
}

#[test]
fn opening_a_peek_rejects_an_untainted_summary() {
    let mut reply = batch(A, 0..2, 2);
    reply["entries"][1]["summary"] = json!(DisplayText::new("summary", TextOrigin::Human));
    let mut link = connected(reply);
    assert!(matches!(
        link.peek(CARD, A, Instant::now()),
        Err(LinkError::Protocol)
    ));
    assert!(link.snapshot().is_none());
    assert_eq!(link.client_mut().calls.len(), 1);
}

#[test]
fn a_tainted_engine_summary_cannot_replace_the_last_good_timeline() {
    let now = Instant::now();
    let mut first = batch(A, 0..2, 2);
    first["entries"][1]["summary"] = json!(DisplayText::new("summary", TextOrigin::Model));
    let mut link = connected(first);
    let mut peek = link.peek(CARD, A, now).unwrap();
    let before = peek.view().clone();
    let mut next = batch(A, 2..4, 4);
    // Marking manager text as tainted does not make it a worker or model summary.
    next["entries"][1]["summary"]["origin"] = json!("engine");
    link.client_mut().reply = next;
    assert_eq!(
        link.poll_peek(&mut peek, now + SECOND),
        Err(LinkError::Protocol)
    );
    assert_eq!(peek.view(), &before);
    assert!(link.snapshot().is_none());
}

#[test]
fn raw_log_checks_the_source_of_every_line() {
    for origin in [
        TextOrigin::Engine,
        TextOrigin::Human,
        TextOrigin::Model,
        TextOrigin::External,
    ] {
        let mut link = connected(batch(A, 0..0, 0));
        let peek = link.peek(CARD, A, Instant::now()).unwrap();
        link.client_mut().reply = json!({
            "attempt_id":A, "page":0, "pages":2,
            "lines":[DisplayText::new("first", TextOrigin::Worker), DisplayText::new("second", origin)]
        });
        assert_eq!(
            link.raw_log(&peek, 0),
            Err(LinkError::Protocol),
            "{origin:?}"
        );
        assert!(link.snapshot().is_none());
        assert_eq!(link.client_mut().calls.len(), 2);
    }
}
