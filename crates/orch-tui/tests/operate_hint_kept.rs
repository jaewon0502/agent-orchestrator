//! A hint that the person types while an AI is asked about the hold, on the Mock engine
//! (DESIGN.md §25.5). The answer of the AI changes nothing that the hint is about, so the text
//! stays. A hold that changed still never gets the text meant for the old one.
//!
//! The harness is the one of `operate_running_reasons.rs`: a virtual clock and the Mock engine.
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use orch_client::{ClientError, EngineClient};
use orch_contract::{
    ActionParams as P, ActionRequest, ActionResponse, Locale, MessageKey, PlainMessageRef,
    Snapshot, UxEvent,
};
use orch_mock::{MockEngine, scenario_dir};
use orch_tui::{
    i18n::ScreenText as T,
    link::{EngineLink, LinkAccess},
    maedeup::operate::Operate,
};
use ratatui::{Terminal, backend::TestBackend};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    thread,
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(20);

/// The engine's diagnosis from now on, once a test has replaced the scenario's.
type Report = Arc<Mutex<Option<Value>>>;

/// How the engine takes a question for the diagnosis.
#[derive(Default)]
struct Asked {
    /// The answer comes later than the client waits.
    late: AtomicBool,
    times: AtomicUsize,
}

struct Client {
    mock: Arc<Mutex<MockEngine>>,
    report: Report,
    asked: Arc<Asked>,
}

impl Client {
    fn mock(&self) -> Result<MutexGuard<'_, MockEngine>, ClientError> {
        Ok(self.mock.lock().unwrap())
    }
}

impl EngineClient for Client {
    fn hello(&mut self) -> Result<String, ClientError> {
        self.mock()?.hello()
    }
    fn snapshot(&mut self) -> Result<Snapshot, ClientError> {
        self.mock()?.snapshot()
    }
    fn events(&mut self, seq: i64) -> Result<Vec<UxEvent>, ClientError> {
        self.mock()?.events(seq)
    }
    fn act(&mut self, request: &ActionRequest) -> Result<ActionResponse, ClientError> {
        self.mock()?.act(request)
    }
    fn query(&mut self, name: &str, args: &Value) -> Result<Value, ClientError> {
        if name == "diagnosis" {
            self.asked.times.fetch_add(1, SeqCst);
            if self.asked.late.load(SeqCst) {
                return Err(ClientError::Offline("timed out".into()));
            }
        }
        let answer = self.mock()?.query(name, args)?;
        let report = self.report.lock().unwrap().clone();
        Ok(report.filter(|_| name == "diagnosis").unwrap_or(answer))
    }
}

struct Rig {
    screen: Operate,
    mock: Arc<Mutex<MockEngine>>,
    report: Report,
    asked: Arc<Asked>,
    now: Instant,
    size: (u16, u16),
}

fn scenario(name: &str) -> Value {
    let path = scenario_dir().join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

impl Rig {
    fn start(data: &Value, seconds: f64) -> Self {
        let mut mock = MockEngine::from_json(&data.to_string()).unwrap();
        mock.advance(seconds).unwrap();
        let mock = Arc::new(Mutex::new(mock));
        let report = Report::default();
        let asked = Arc::<Asked>::default();
        let shared = (Arc::clone(&mock), Arc::clone(&report), Arc::clone(&asked));
        let now = Instant::now();
        let screen = Operate::new(
            move || {
                let client = Client {
                    mock: Arc::clone(&shared.0),
                    report: Arc::clone(&shared.1),
                    asked: Arc::clone(&shared.2),
                };
                let mut link =
                    EngineLink::new(client).with_access(|_| LinkAccess::Operate { leased: false });
                link.connect()?;
                link.watch_foreground(|_| Ok(()))
            },
            now,
        );
        let mut rig = Self {
            screen,
            mock,
            report,
            asked,
            now,
            size: (200, 80),
        };
        rig.until("a connection", |r| r.screen.connected());
        rig.settle();
        // A goal that waits for nothing starts on the home.
        if rig.screen.open_goal().is_none() {
            rig.key('g');
            rig.settle();
        }
        rig
    }

    /// One turn of the terminal loop: take in the engine's news, then draw.
    fn draw(&mut self) -> String {
        self.screen.update(self.now);
        let mut terminal = Terminal::new(TestBackend::new(self.size.0, self.size.1)).unwrap();
        let done = terminal
            .draw(|f| f.render_widget(&self.screen, f.area()))
            .unwrap();
        let (buffer, mut text) = (done.buffer, String::new());
        for y in 0..self.size.1 {
            let mut x = 0;
            while x < self.size.0 {
                let symbol = buffer[(x, y)].symbol();
                text.push_str(symbol);
                x += ratatui::text::Span::raw(symbol).width().max(1) as u16;
            }
            text.push('\n');
        }
        text
    }

    /// Let the shown page stay long enough for a key to act on it.
    fn settle(&mut self) {
        self.draw();
        let end = Instant::now() + LIMIT;
        while self.screen.connected() && self.screen.looking() {
            assert!(Instant::now() < end, "no lookup");
            thread::sleep(Duration::from_millis(2));
            self.draw();
        }
        self.now += Duration::from_secs(1);
        self.draw();
    }

    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let end = Instant::now() + LIMIT;
        loop {
            let shown = self.draw();
            if done(self) {
                return;
            }
            assert!(Instant::now() < end, "no {what}:\n{shown}");
            self.now += Duration::from_millis(50);
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn until_shown(&mut self, text: &str) {
        let end = Instant::now() + LIMIT;
        while !self.draw().contains(text) {
            assert!(Instant::now() < end, "no {text:?}:\n{}", self.draw());
            self.now += Duration::from_millis(50);
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Open the diagnosis of the selected hold and leave it standing.
    fn diagnose(&mut self) {
        self.enter();
        self.until_shown(ko(T::Tries));
        self.settle();
    }

    fn event(&mut self, key: KeyEvent) -> bool {
        self.screen.handle(Event::Key(key), self.now)
    }

    fn press(&mut self, code: KeyCode) {
        assert!(!self.event(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    fn key(&mut self, c: char) {
        self.press(KeyCode::Char(c));
    }

    fn enter(&mut self) {
        self.press(KeyCode::Enter);
    }

    fn sent(&self) -> Vec<ActionRequest> {
        self.mock.lock().unwrap().requests().to_vec()
    }

    fn advance(&mut self, seconds: f64) {
        self.mock.lock().unwrap().advance(seconds).unwrap();
    }
}

fn ko(text: T) -> &'static str {
    text.text(Locale::Ko)
}

const TYPED: &str = "my own words";
const ITEM: &str = "unhold:C00012";

/// The scenario with the AI still busy, and `events` that come 30 seconds after the start.
fn asked(events: impl FnOnce(&Value) -> Vec<Value>) -> (Value, Value) {
    let mut data = scenario("s4_ask_ai_explain");
    let reply = &mut data["responses"][0];
    let answered = reply["events"].as_array_mut().unwrap().pop().unwrap();
    let ask = &mut reply["queries"]["diagnosis"]["cause_ask"];
    let explained = ask.clone();
    ask["state"] = json!("asked");
    ask["explain"] = Value::Null;
    let mut report = reply["queries"]["diagnosis"].clone();
    report["cause_ask"] = explained;
    let events = events(&answered).into_iter();
    data["script"] = events
        .map(|event| json!({"after_s": 30, "event": event}))
        .collect();
    (data, report)
}

/// The event that the AI's question about the held card came to this state.
fn told(answered: &Value, state: &str) -> Value {
    let mut event = answered.clone();
    event["card"]["cause_ask"] = json!(state);
    event
}

/// What the page says when the AI gave no answer.
fn no_answer() -> String {
    let message = PlainMessageRef {
        key: MessageKey::CauseAskNoAnswer,
        args: Default::default(),
    };
    let parts = orch_tui::i18n::label(Locale::Ko, &message).unwrap();
    parts
        .iter()
        .map(|part| match part {
            orch_tui::i18n::Part::Literal(text) => *text,
            other => panic!("{other:?}"),
        })
        .collect()
}

/// Ask the AI, then type a hint while it is busy.
fn typing(data: &Value) -> Rig {
    let mut r = Rig::start(data, 0.0);
    r.diagnose();
    r.key('5');
    r.until_shown(ko(T::AiAsked));
    r.settle();
    r.key('1');
    TYPED.chars().for_each(|c| r.key(c));
    r.settle();
    assert!(r.draw().contains(TYPED));
    r
}

impl Rig {
    /// The scripted events arrive, and the engine's diagnosis is `report` from then on.
    fn news(&mut self, report: &Value) {
        *self.report.lock().unwrap() = Some(report.clone());
        self.advance(31.0);
    }

    /// The input line is gone with its text, and Enter sends no hint.
    fn dropped(&mut self, what: &str) {
        self.until(what, |r| r.screen.notice() == Some(T::DraftDropped));
        assert!(!self.draw().contains(TYPED), "{what}");
        for _ in 0..2 {
            self.settle();
            self.enter();
        }
        self.settle();
        let hints = |r: &ActionRequest| matches!(r.params, P::HoldRetryHint { .. });
        assert!(!self.sent().iter().any(hints), "{what}");
    }
}

#[test]
fn a_typed_hint_stays_when_the_ai_answers_or_fails() {
    let (_, answered) = asked(|_| Vec::new());
    let mut failed = answered.clone();
    failed["cause_ask"]["state"] = json!("failed");
    failed["cause_ask"]["explain"] = Value::Null;
    failed["cause_ask"]["failed"] = json!({"key": "cause_ask.no_answer", "args": {}});
    for (state, report, shown) in [
        ("answered", answered, ko(T::AiHint).to_owned()),
        ("failed", failed, no_answer()),
    ] {
        let (data, _) = asked(|event| vec![told(event, state)]);
        let mut r = typing(&data);
        assert!(!r.draw().contains(&shown), "{state}");
        r.news(&report);
        r.until_shown(&shown);
        assert!(r.draw().contains(TYPED), "{state}:\n{}", r.draw());
        assert_ne!(r.screen.notice(), Some(T::DraftDropped), "{state}");
        // The page is new, so it has to stand before Enter acts on it.
        let before = r.sent().len();
        r.enter();
        assert_eq!(r.screen.notice(), Some(T::Changed), "{state}");
        assert_eq!(r.sent().len(), before, "{state}");
        r.settle();
        r.enter();
        r.until_shown(ko(T::HumanOnly));
        let sent = r.sent();
        let P::HoldRetryHint { card_id, hint } = &sent.last().unwrap().params else {
            panic!("{sent:?}")
        };
        assert_eq!((card_id.as_str(), hint.as_str()), ("C00012", TYPED));
    }
}

/// A diagnosis that comes too late says nothing about the hold, so the text stays. It goes out
/// only once the engine has answered again.
#[test]
fn a_typed_hint_stays_when_the_diagnosis_comes_too_late() {
    let (data, report) = asked(|event| vec![told(event, "answered")]);
    let mut r = typing(&data);
    let requests = r.sent().len();
    let times = r.asked.times.load(SeqCst);
    r.asked.late.store(true, SeqCst);
    r.news(&report);
    r.until_shown(ko(T::LoadFailed));
    for _ in 0..5 {
        r.settle();
        thread::sleep(Duration::from_millis(5));
    }
    assert!(r.draw().contains(TYPED), "{}", r.draw());
    assert_eq!(r.asked.times.load(SeqCst), times + 1);
    // `r` is a letter here.
    assert!(r.draw().contains(ko(T::OldEnter)), "{}", r.draw());

    r.enter();
    assert_eq!(r.screen.notice(), Some(T::Loading));
    r.until_shown(ko(T::LoadFailed));
    assert_eq!(r.asked.times.load(SeqCst), times + 2);

    r.asked.late.store(false, SeqCst);
    r.settle();
    r.enter();
    r.until_shown(ko(T::AiHint));
    assert_eq!(r.screen.notice(), None);
    assert!(!r.draw().contains(ko(T::Old)), "{}", r.draw());
    assert!(r.draw().contains(TYPED), "{}", r.draw());
    assert_eq!(r.sent().len(), requests);
    r.settle();
    r.enter();
    r.until_shown(ko(T::HumanOnly));
    assert_eq!(r.sent().len(), requests + 1);
}

/// The answer about another hold of the goal is news to its own page alone.
#[test]
fn a_typed_hint_stays_when_the_ai_answers_about_another_hold() {
    let other = |event: &Value, ask: &str| {
        let mut event = told(event, ask);
        event["card"]["card_id"] = json!("C00013");
        event["card"]["lineage_id"] = json!("L13");
        event["card"]["attempt_id"] = json!("A00023");
        event
    };
    let (mut data, report) = asked(|event| vec![other(event, "answered")]);
    let held = other(&data["script"][0]["event"], "asked")["card"].take();
    let cards = data["snapshot"]["cards"].as_array_mut().unwrap();
    *cards.iter_mut().find(|c| c["card_id"] == "C00013").unwrap() = held;
    let mut waiting = report;
    waiting["cause_ask"]["state"] = json!("asked");
    waiting["cause_ask"]["explain"] = Value::Null;
    let mut r = typing(&data);
    r.news(&waiting);
    let end = Instant::now() + Duration::from_millis(300);
    while Instant::now() < end {
        r.settle();
        thread::sleep(Duration::from_millis(5));
    }
    let state = r.mock.lock().unwrap().state().clone();
    let card = state.cards.iter().find(|c| c.card_id == "C00013").unwrap();
    assert_eq!(
        serde_json::to_value(card.cause_ask).unwrap(),
        json!("answered")
    );
    assert!(r.draw().contains(TYPED), "{}", r.draw());
    assert_ne!(r.screen.notice(), Some(T::DraftDropped));
}

/// An answer that comes together with another change does not carry the text over it.
#[test]
fn a_typed_hint_goes_when_its_hold_changes_with_the_answer() {
    let item = scenario("s4_ask_ai_explain")["snapshot"]["todo"]["decide_now"][0].take();
    assert_eq!(item["item_id"], ITEM);

    // The hold is another one now: one more strike, and a new version of its row.
    let (data, mut report) = asked(|event| {
        let (mut event, mut item) = (told(event, "answered"), item.clone());
        event["card"]["hold"]["strikes"] = json!(2);
        item["version"] = json!(2);
        vec![event, json!({"kind": "todo_upsert", "item": item})]
    });
    report["strikes"] = json!(2);
    let mut r = typing(&data);
    r.news(&report);
    r.dropped("a changed hold");

    // The row alone is a newer one.
    let (data, report) = asked(|event| {
        let mut item = item.clone();
        item["version"] = json!(2);
        vec![
            told(event, "answered"),
            json!({"kind": "todo_upsert", "item": item}),
        ]
    });
    let mut r = typing(&data);
    r.news(&report);
    r.dropped("a newer row");

    // The hold is over.
    let (data, report) = asked(|event| {
        let mut event = told(event, "answered");
        event["card"]["state"] = json!("ready");
        event["card"]["hold"] = Value::Null;
        event["card"].as_object_mut().unwrap().remove("cause_ask");
        vec![json!({"kind": "todo_removed", "item_id": ITEM}), event]
    });
    let mut r = typing(&data);
    r.news(&report);
    r.dropped("a lifted hold");

    // The diagnosis says something else about the failure too.
    let (data, mut report) = asked(|event| vec![told(event, "answered")]);
    report["blocked_dependents"] = json!(9);
    let mut r = typing(&data);
    r.news(&report);
    r.dropped("another diagnosis");
}

/// The hold is over and another card's takes its place in the list.
#[test]
fn a_typed_hint_never_goes_to_the_hold_that_takes_the_place() {
    let item = scenario("s4_ask_ai_explain")["snapshot"]["todo"]["decide_now"][0].take();
    let (data, report) = asked(|event| {
        let (mut over, mut next, mut item) =
            (told(event, "answered"), told(event, "answered"), item);
        over["card"]["state"] = json!("ready");
        over["card"]["hold"] = Value::Null;
        next["card"]["card_id"] = json!("C00013");
        next["card"]["lineage_id"] = json!("L13");
        next["card"]["attempt_id"] = json!("A00023");
        item["item_id"] = json!("unhold:C00013");
        item["target"]["id"] = json!("C00013");
        item["title"]["args"]["card"] = json!("C00013");
        item["title"]["args"]["lineage_id"] = json!("L13");
        vec![
            json!({"kind": "todo_removed", "item_id": ITEM}),
            over,
            next,
            json!({"kind": "todo_upsert", "item": item}),
        ]
    });
    let mut report = report;
    report["card_id"] = json!("C00013");
    report["lineage_id"] = json!("L13");
    report["cause_ask"]["explain"]["card_id"] = json!("C00013");
    let mut r = typing(&data);
    r.news(&report);
    r.dropped("another card");
}

/// The suggestion that came while the person typed is offered only when they ask for the hint
/// again, and it still does not go out as it is.
#[test]
fn a_suggestion_that_came_meanwhile_is_still_changed_before_it_is_sent() {
    let (data, report) = asked(|event| vec![told(event, "answered")]);
    let mut r = typing(&data);
    r.news(&report);
    r.until_shown(ko(T::AiHint));
    r.settle();
    assert!(!r.draw().contains(ko(T::AiBased)));
    r.press(KeyCode::Esc);
    r.settle();
    assert!(!r.draw().contains(TYPED));
    r.key('1');
    r.settle();
    assert!(r.draw().contains(ko(T::AiBased)));
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::EditFirst));
    assert_eq!(r.sent().len(), 1, "only the question");
}
