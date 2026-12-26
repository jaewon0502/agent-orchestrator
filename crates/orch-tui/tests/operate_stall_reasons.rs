//! The reason that the engine gives for a card that does not move, on screen 4 (DESIGN.md
//! §25.5). It comes as a code in the activity of the card. The screen says it in words, never
//! shows the code, and takes no action or decision from it.
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use orch_client::{ClientError, EngineClient};
use orch_contract::{ActionRequest, ActionResponse, Locale, Snapshot, UxEvent};
use orch_mock::{MockEngine, scenario_dir};
use orch_tui::{
    i18n::ScreenText as T,
    link::{EngineLink, LinkAccess},
    maedeup::{Maedeup, operate::Operate},
};
use ratatui::{Terminal, backend::TestBackend};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

/// The card whose reason is tested, another card of the snapshot, and the snapshot's time.
const CARD: &str = "C00099";
const OTHER: &str = "C00017";
const TITLE: &str = "멈춘 카드";

struct Client(Arc<Mutex<MockEngine>>);

impl EngineClient for Client {
    fn hello(&mut self) -> Result<String, ClientError> {
        self.0.lock().unwrap().hello()
    }
    fn snapshot(&mut self) -> Result<Snapshot, ClientError> {
        self.0.lock().unwrap().snapshot()
    }
    fn events(&mut self, seq: i64) -> Result<Vec<UxEvent>, ClientError> {
        self.0.lock().unwrap().events(seq)
    }
    fn act(&mut self, request: &ActionRequest) -> Result<ActionResponse, ClientError> {
        self.0.lock().unwrap().act(request)
    }
    fn query(&mut self, name: &str, args: &Value) -> Result<Value, ClientError> {
        self.0.lock().unwrap().query(name, args)
    }
}

struct Rig {
    screen: Operate,
    mock: Arc<Mutex<MockEngine>>,
    now: Instant,
}

impl Rig {
    fn start(data: &Value) -> Self {
        Self::start_at(data, 0.0)
    }

    fn start_at(data: &Value, seconds: f64) -> Self {
        let mut mock = MockEngine::from_json(&data.to_string()).unwrap();
        mock.advance(seconds).unwrap();
        let mock = Arc::new(Mutex::new(mock));
        let shared = Arc::clone(&mock);
        let now = Instant::now();
        let screen = Operate::new(
            move || {
                let mut link = EngineLink::new(Client(Arc::clone(&shared)))
                    .with_access(|_| LinkAccess::Operate { leased: false });
                link.connect()?;
                link.watch_foreground(|_| Ok(()))
            },
            now,
        );
        let mut rig = Self { screen, mock, now };
        let end = Instant::now() + Duration::from_secs(20);
        while !rig.screen.connected() {
            assert!(Instant::now() < end, "no connection");
            rig.draw(200);
            rig.now += Duration::from_millis(50);
            thread::sleep(Duration::from_millis(2));
        }
        rig.settle();
        if rig.screen.open_goal().is_none() {
            rig.press(KeyCode::Char('g'));
            rig.settle();
        }
        rig
    }

    fn draw(&mut self, width: u16) -> String {
        const HEIGHT: u16 = 120;
        self.screen.update(self.now);
        let mut terminal = Terminal::new(TestBackend::new(width, HEIGHT)).unwrap();
        let done = terminal
            .draw(|f| f.render_widget(&self.screen, f.area()))
            .unwrap();
        let (buffer, mut text) = (done.buffer, String::new());
        for y in 0..HEIGHT {
            let mut x = 0;
            while x < width {
                let symbol = buffer[(x, y)].symbol();
                text.push_str(symbol);
                x += ratatui::text::Span::raw(symbol).width().max(1) as u16;
            }
            text.push('\n');
        }
        text
    }

    fn settle(&mut self) {
        self.draw(200);
        let end = Instant::now() + Duration::from_secs(20);
        while self.screen.connected() && self.screen.looking() {
            assert!(Instant::now() < end, "no lookup");
            thread::sleep(Duration::from_millis(2));
            self.draw(200);
        }
        self.now += Duration::from_secs(1);
        self.draw(200);
    }

    fn press(&mut self, code: KeyCode) {
        let key = Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        assert!(!self.screen.handle(key, self.now));
    }
}

/// `home_running` with one more card in this state, and this object in its activity.
fn data(state: &str, object: Value) -> Value {
    let path = scenario_dir().join("home_running.json");
    let mut data: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let at = data["snapshot"]["at"].clone();
    let cards = data["snapshot"]["cards"].as_array_mut().unwrap();
    let mut card = cards
        .iter()
        .find(|c| c["card_id"] == OTHER)
        .unwrap()
        .clone();
    card["card_id"] = json!(CARD);
    card["title"]["text"] = json!(TITLE);
    card["state"] = json!(state);
    card["hold"] = Value::Null;
    card["activity"] = json!({"at": at, "verb": "idle", "object": object, "stage": null,
        "idle_s": 0, "tool_calls": 0});
    cards.push(card);
    data
}

fn engine(code: &str) -> Value {
    json!({"text": code, "origin": "engine", "tainted": false, "truncated": false})
}

fn ko(text: T) -> &'static str {
    text.text(Locale::Ko)
}

/// The line of the card list about the card.
fn line(shown: &str) -> String {
    let from = shown.find(ko(T::CardsNow)).expect("the card list");
    let start = shown[from..]
        .find(&format!("  {CARD} "))
        .unwrap_or_else(|| panic!("no card:\n{shown}"));
    shown[from + start..].lines().next().unwrap().to_owned()
}

/// What the line says after the state of the card, without the note on who acts.
fn said(state: &str, object: Value) -> String {
    let line = line(&Rig::start(&data(state, object)).draw(200));
    let line = line.split_once(TITLE).unwrap().1.trim_end();
    let line = line.trim_end_matches(['│', ' ']);
    let rest = line.strip_suffix(ko(T::NoAsk)).expect("nobody is asked");
    let rest = rest.trim_end_matches(" · ").trim_start_matches(" · ");
    rest.split_once(" · ").map_or("", |(_, why)| why).to_owned()
}

fn because(why: &str) -> String {
    format!("{}: {why}", ko(T::Why))
}

fn epoch() -> f64 {
    data("ready", Value::Null)["snapshot"]["at"]
        .as_f64()
        .unwrap()
}

#[test]
fn every_code_of_the_engine_is_said_in_words() {
    // `Stall::code` of the engine's manager, but for `working` and `order:next_step`, which it
    // does not send.
    for (state, code, text) in [
        ("held", "card:held_card_problem", T::HeldCard),
        ("held", "implementation:held_strikes", T::HeldStrikes),
        ("held", "card:held_blocked", T::HeldBlocked),
        ("held", "environment:held_infra", T::HeldInfra),
        ("held", "order:held_overlap", T::HeldOverlap),
        ("held", "person:held_human_undo", T::HeldUndo),
        ("held", "person:held_one_way", T::HeldOneWay),
        ("stopped", "person:stopped", T::WhyHuman),
        ("ready", "person:paused", T::StallPaused),
        ("waiting", "order:goal_not_active", T::StallGoal),
        ("waiting", "order:lineage_held", T::StallLineage),
        ("ready", "order:merge_queue_full", T::StallQueueFull),
        ("ready", "order:worker_limit", T::StallWorkerLimit),
        ("ready", "environment:no_route", T::StallNoRoute),
        ("judging", "environment:no_route", T::StallNoRoute),
        (
            "ready",
            "environment:environment_check_failed",
            T::StallCheck,
        ),
        ("ready", "environment:baseline_unusable", T::StallBaseline),
        ("ready", "environment:worker_unavailable", T::StallWorker),
        ("ready", "environment:admission", T::StallAdmission),
        ("ready", "environment:lease_lost", T::StallLease),
        ("ready", "card:unreadable", T::StallUnreadable),
        ("ready", "card:no_build", T::StallNoBuild),
    ] {
        assert_eq!(said(state, engine(code)), because(ko(text)), "{code}");
    }
    // The state already says it.
    assert_eq!(said("waiting_env", engine("environment:waiting_env")), "");
}

#[test]
fn a_card_is_named_only_if_the_snapshot_has_it() {
    for (code, text) in [
        ("order:dependency", T::StallDependency),
        ("order:awaits_build", T::StallAwaitsBuild),
        ("order:behind", T::StallBehind),
    ] {
        let named = said("waiting", engine(&format!("{code} {OTHER}")));
        let start = because(&format!("{}: {OTHER} [", ko(text)));
        assert!(named.starts_with(&start), "{named}");
        for id in ["C88888", "rm-rf/$HOME"] {
            let unnamed = said("waiting", engine(&format!("{code} {id}")));
            assert_eq!(unnamed, because(ko(text)));
        }
    }
}

#[test]
fn a_retry_counts_from_the_snapshot_and_a_past_one_promises_nothing() {
    let at = epoch();
    let retry = |time: f64| said("ready", engine(&format!("environment:retry_at {time:.0}")));
    let left = because(&format!("{} 120", ko(T::StallRetry)));
    assert_eq!(retry(at + 120.0), left);
    for passed in [at, at - 500.0, 0.0] {
        assert_eq!(retry(passed), because(ko(T::StallRetryPast)));
    }
    for bad in ["NaN", "inf", "-5", "1e9", "1.5", "9999999999999", "soon"] {
        let said = said("ready", engine(&format!("environment:retry_at {bad}")));
        assert_eq!(said, because(ko(T::NotGiven)), "{bad}");
    }
}

/// The engine gives this reason also to a card whose judges are all set aside for a while: that
/// card has not failed (`StallCode::RetryAt`).
#[test]
fn the_words_of_a_retry_claim_no_failure() {
    for text in [T::StallRetry, T::StallRetryPast] {
        assert!(!text.text(Locale::Ko).contains("실패"), "{text:?}");
        assert!(!text.text(Locale::En).contains("fail"), "{text:?}");
    }
}

#[test]
fn an_unknown_reason_is_told_by_its_class_alone() {
    for (class, text) in [
        ("environment", T::StallEnvironment),
        ("implementation", T::StallImplementation),
        ("card", T::StallCard),
        ("order", T::StallOrder),
        ("person", T::StallPerson),
    ] {
        for code in ["something_new", "something_new C00017", "held_new"] {
            let said = said("waiting", engine(&format!("{class}:{code}")));
            assert_eq!(said, because(ko(text)), "{class}:{code}");
        }
    }
    // The contract drops terminal controls before the screen reads the code.
    for (code, text) in [
        ("order:\u{1b}[31mred", T::StallOrder),
        ("order:dependency C\u{7}1", T::StallDependency),
    ] {
        assert_eq!(said("waiting", engine(code)), because(ko(text)));
    }
}

#[test]
fn what_is_not_a_reason_of_the_engine_changes_nothing() {
    let long = format!("order:{}", "a".repeat(5000));
    let long_id = format!("order:dependency {}", "C".repeat(5000));
    let mut objects: Vec<Value> = [
        "",
        ":",
        "order",
        "order:",
        ":paused",
        "working",
        "order:next_step",
        "weather:rain",
        "Order:paused",
        "order:Paused",
        "person:paused C00017",
        "order:dependency",
        "order:dependency ",
        "order:dependency C00017 C00018",
        "order:dependency  C00017",
        "order:paused\n",
        "order:다른_일",
        " order:goal_not_active",
        "environment:retry_at",
        &long,
        &long_id,
    ]
    .map(engine)
    .to_vec();
    for (key, value) in [
        ("origin", json!("worker")),
        ("origin", json!("model")),
        ("origin", json!("human")),
        ("truncated", json!(true)),
    ] {
        let mut object = engine("order:goal_not_active");
        // The contract refuses text of a worker or a model that is not marked so.
        object["tainted"] = json!(true);
        object[key] = value;
        objects.push(object);
    }
    for object in objects {
        assert_eq!(
            said("waiting", object.clone()),
            because(ko(T::NotGiven)),
            "{object}"
        );
        // A state that explains itself gets no such note, as before.
        assert_eq!(said("checking", object.clone()), "", "{object}");
    }
}

#[test]
fn an_engine_that_sends_no_reason_is_drawn_as_before() {
    let mut without = data("waiting", Value::Null);
    let cards = without["snapshot"]["cards"].as_array_mut().unwrap();
    cards.last_mut().unwrap()["activity"] = Value::Null;
    let line = line(&Rig::start(&without).draw(200));
    for text in [T::CardWaiting, T::NotGiven, T::NoAsk] {
        assert!(line.contains(ko(text)), "{line}");
    }
}

#[test]
fn a_running_card_takes_no_reason_from_its_activity() {
    let shown = Rig::start(&data("running", engine("environment:no_route"))).draw(200);
    let line = line(&shown);
    assert!(line.contains(ko(T::DoIdle)), "{line}");
    assert!(!line.contains(ko(T::Why)), "{line}");
}

#[test]
fn a_hold_and_its_reason_are_said_once() {
    let mut held = data("held", engine("implementation:held_strikes"));
    let cards = held["snapshot"]["cards"].as_array_mut().unwrap();
    let hold = cards.iter().find(|c| !c["hold"].is_null()).unwrap()["hold"].clone();
    let card = cards.last_mut().unwrap();
    card["hold"] = hold;
    card["hold"]["hold_kind"] = json!("strikes");
    card["hold"]["strikes"] = json!(3);
    let line = line(&Rig::start(&held).draw(200));
    assert_eq!(line.matches(ko(T::HeldStrikes)).count(), 1, "{line}");
    assert_eq!(line.matches(ko(T::Why)).count(), 1, "{line}");
    assert!(
        line.contains(&format!("{} 3", ko(T::HeldStrikes))),
        "{line}"
    );
}

#[test]
fn a_reason_adds_no_decision_and_no_key_and_fits_a_narrow_screen() {
    let code = format!("order:dependency {OTHER}");
    let mut with = Rig::start(&data("waiting", engine(&code)));
    let mut without = Rig::start(&data("waiting", Value::Null));
    let (shown, before) = (with.draw(200), without.draw(200));
    for text in [T::YouDecide, T::SeeOnly, T::ViewOnly, T::DecideNow] {
        let count = |s: &str| s.matches(ko(text)).count();
        assert_eq!(count(&shown), count(&before), "{text:?}");
    }
    let keys = |s: &str| s.trim_end().lines().last().unwrap().to_owned();
    assert_eq!(keys(&shown), keys(&before));
    for c in ['1', '2', '3', 'x', 'd', 'r'] {
        with.press(KeyCode::Char(c));
        with.settle();
    }
    assert!(with.mock.lock().unwrap().requests().is_empty());

    let mut narrow = Rig::start(&data("waiting", engine(&code)));
    let shown: String = narrow.draw(60).split_whitespace().collect();
    let all: String = ko(T::StallDependency).split_whitespace().collect();
    assert!(shown.replace('│', "").contains(&all), "{shown}");
    assert!(!shown.contains("order:"));
}

#[test]
fn a_narrow_home_keeps_the_state_before_the_reason() {
    let data = data("ready", engine("environment:no_route"));
    let mock = MockEngine::from_json(&data.to_string()).unwrap();
    let mut home = Maedeup::from_snapshot(Some(mock.state()));
    assert!(!home.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    for (width, whole) in [(60, false), (80, false), (200, true)] {
        let mut terminal = Terminal::new(TestBackend::new(width, 60)).unwrap();
        terminal.draw(|f| f.render_widget(&home, f.area())).unwrap();
        let text = terminal.backend().to_string();
        let row = text.lines().find(|l| l.contains(CARD)).expect(&text);
        assert!(row.contains("준비됨"), "{width}: {row}");
        assert_eq!(row.contains(ko(T::StallNoRoute)), whole, "{width}: {row}");
    }
}

/// The row of the card on a wide home, after its title.
fn at_home(state: &str, code: &str) -> String {
    row_at_home(&data(state, engine(code)))
}

fn row_at_home(data: &Value) -> String {
    let mock = MockEngine::from_json(&data.to_string()).unwrap();
    let mut home = Maedeup::from_snapshot(Some(mock.state()));
    assert!(!home.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    let mut terminal = Terminal::new(TestBackend::new(200, 60)).unwrap();
    terminal.draw(|f| f.render_widget(&home, f.area())).unwrap();
    let text = terminal.backend().to_string();
    let row = text.lines().find(|l| l.contains(CARD)).expect(&text);
    row.split_once(TITLE).unwrap().1.to_owned()
}

#[test]
fn a_card_that_waits_for_its_review_or_its_merge_says_why_on_both_screens() {
    let at = epoch();
    let retry = format!("environment:retry_at {:.0}", at + 90.0);
    let dependency = format!("order:dependency {OTHER}");
    for (state, code, text) in [
        (
            "judging",
            retry.as_str(),
            format!("{} 90", ko(T::StallRetry)),
        ),
        (
            "judging",
            "environment:no_route",
            ko(T::StallNoRoute).into(),
        ),
        ("queued", "person:one_way_review", ko(T::StallOneWay).into()),
        (
            "judging",
            "environment:admission",
            ko(T::StallAdmission).into(),
        ),
        (
            "judging",
            "environment:lease_lost",
            ko(T::StallLease).into(),
        ),
        ("judging", "person:paused", ko(T::StallPaused).into()),
        (
            "queued",
            retry.as_str(),
            format!("{} 90", ko(T::StallRetry)),
        ),
        (
            "queued",
            &dependency,
            format!("{}: {OTHER}", ko(T::StallDependency)),
        ),
        ("queued", "environment:lease_lost", ko(T::StallLease).into()),
        (
            "queued",
            "environment:merge_queue_stopped",
            ko(T::StallQueueStopped).into(),
        ),
        (
            "queued",
            "environment:repo_changed",
            ko(T::StallRepoChanged).into(),
        ),
        (
            "judging",
            "environment:no_cross_verifier",
            ko(T::StallOneModel).into(),
        ),
        (
            "merging",
            &dependency,
            format!("{}: {OTHER}", ko(T::StallDependency)),
        ),
        (
            "ready",
            &dependency,
            format!("{}: {OTHER}", ko(T::StallDependency)),
        ),
    ] {
        let page = said(state, engine(code));
        assert!(page.starts_with(&because(&text)), "{state} {code}: {page}");
        let home = at_home(state, code);
        assert!(
            home.contains(&format!(" · {text}")),
            "{state} {code}: {home}"
        );
        for shown in [&page, &home] {
            assert!(!shown.contains(code), "{state} {code}: {shown}");
        }
    }
}

#[test]
fn a_lost_screen_is_not_told_as_a_persons_pause() {
    let lost = said("ready", engine("environment:lease_lost"));
    let paused = said("ready", engine("person:paused"));
    assert_ne!(lost, paused);
    for person in [T::WhyHuman, T::StallPerson, T::StallPaused] {
        assert!(!lost.contains(ko(person)), "{lost}");
    }
}

/// The card on hold of this kind, with this code.
fn on_hold(kind: &str, object: Value) -> Value {
    let mut data = data("held", object);
    let cards = data["snapshot"]["cards"].as_array_mut().unwrap();
    let hold = cards.iter().find(|c| !c["hold"].is_null()).unwrap()["hold"].clone();
    let card = cards.last_mut().unwrap();
    card["hold"] = hold;
    card["hold"]["hold_kind"] = json!(kind);
    data
}

#[test]
fn a_hold_for_a_skipped_card_is_not_told_as_a_workers_report() {
    let named = format!("card:dependency_skipped {OTHER}");
    let text = format!("{}: {OTHER}", ko(T::StallSkipped));
    let data = on_hold("blocked", engine(&named));
    let page = line(&Rig::start(&data).draw(200));
    let home = row_at_home(&data);
    for shown in [&page, &home] {
        assert!(shown.contains(&text), "{shown}");
        assert!(!shown.contains(ko(T::HeldBlocked)), "{shown}");
        assert!(!shown.contains("dependency_skipped"), "{shown}");
    }
    // A card that the snapshot does not have is not named.
    for id in ["C88888", "C\u{7}8\u{1b}[31m8888"] {
        let data = on_hold("blocked", engine(&format!("card:dependency_skipped {id}")));
        let page = line(&Rig::start(&data).draw(200));
        assert!(page.contains(ko(T::StallSkipped)), "{page}");
        assert!(!page.contains("8888"), "{page}");
    }
}

#[test]
fn any_other_hold_keeps_its_kind_as_the_reason() {
    let long = format!("card:dependency_skipped {}", "C".repeat(5000));
    let mut worker = engine(&format!("card:dependency_skipped {OTHER}"));
    worker["origin"] = json!("worker");
    worker["tainted"] = json!(true);
    let mut objects = vec![Value::Null, worker];
    objects.extend(
        [
            "card:held_blocked",
            "card:dependency_skipped",
            "card:dependency_skipped ",
            "card:dependency_skipped C00017 C00018",
            "card:dependency_skipped 다른_카드",
            "order:dependency_skipped C00017",
            "card:something_new C00017",
            "environment:admission",
            &long,
        ]
        .map(engine),
    );
    for object in objects {
        let page = line(&Rig::start(&on_hold("blocked", object.clone())).draw(200));
        let why = because(ko(T::HeldBlocked));
        assert!(page.contains(&why), "{object}: {page}");
        assert!(!page.contains(ko(T::StallSkipped)), "{object}: {page}");
    }
    // The code belongs to a blocked hold alone.
    let code = engine(&format!("card:dependency_skipped {OTHER}"));
    for (kind, text) in [("strikes", T::HeldStrikes), ("infra", T::HeldInfra)] {
        let data = on_hold(kind, code.clone());
        let page = line(&Rig::start(&data).draw(200));
        assert!(page.contains(&because(ko(text))), "{page}");
        for shown in [page, row_at_home(&data)] {
            assert!(!shown.contains(ko(T::StallSkipped)), "{shown}");
        }
    }
}

#[test]
fn a_hold_for_a_skipped_card_is_still_a_decision_with_the_same_answers() {
    let read = |code: Option<&str>| {
        let path = scenario_dir().join("hold_blocked.json");
        let mut data: Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let mut set = 0;
        if let Some(code) = code {
            explain(&mut data, code, &mut set);
            assert!(set > 0);
        }
        let mut rig = Rig::start_at(&data, 16.0);
        let list = rig.draw(200);
        rig.press(KeyCode::Char('3'));
        assert!(rig.mock.lock().unwrap().requests().is_empty());
        rig.press(KeyCode::Enter);
        let end = Instant::now() + Duration::from_secs(20);
        while !rig.draw(200).contains(ko(T::Tries)) {
            assert!(Instant::now() < end, "no diagnosis");
            rig.now += Duration::from_millis(50);
            thread::sleep(Duration::from_millis(2));
        }
        rig.settle();
        // Reading and moving about sends nothing; the key of an answer sends that answer.
        rig.press(KeyCode::Down);
        rig.settle();
        assert!(rig.mock.lock().unwrap().requests().is_empty());
        let page = rig.draw(200);
        rig.press(KeyCode::Char('3'));
        let end = Instant::now() + Duration::from_secs(20);
        while rig.screen.busy() {
            assert!(Instant::now() < end, "no answer");
            rig.draw(200);
            thread::sleep(Duration::from_millis(2));
        }
        rig.settle();
        let sent = rig.mock.lock().unwrap().requests().to_vec();
        assert_eq!(sent.len(), 1);
        (list, page, serde_json::to_value(&sent[0].params).unwrap())
    };
    let (list, page, sent) = read(Some("card:dependency_skipped C00001"));
    let (before, page_before, sent_before) = read(None);
    assert!(list.contains(ko(T::StallSkipped)), "{list}");
    assert!(before.contains(ko(T::HeldBlocked)), "{before}");
    for text in [T::YouDecide, T::DecideNow, T::NoAsk, T::SeeOnly] {
        let count = |s: &str| s.matches(ko(text)).count();
        assert_eq!(count(&list), count(&before), "{text:?}");
    }
    assert!(list.contains(ko(T::YouDecide)), "{list}");
    assert_eq!(page, page_before);
    assert_eq!(sent, sent_before);
}

/// Put the code on every card on hold in the scenario.
fn explain(data: &mut Value, code: &str, set: &mut usize) {
    match data {
        Value::Object(map) => {
            if map.contains_key("lineage_id") && map.get("hold").is_some_and(|h| !h.is_null()) {
                let line = json!({"at": 0.0, "verb": "idle", "object": engine(code),
                    "stage": null, "idle_s": 0, "tool_calls": 0});
                map.insert("activity".into(), line);
                *set += 1;
            }
            map.values_mut().for_each(|v| explain(v, code, set));
        }
        Value::Array(list) => list.iter_mut().for_each(|v| explain(v, code, set)),
        _ => {}
    }
}

/// The reason does not fit into the rows of a narrow window, so the line below them has to say
/// that nothing can go on.
#[test]
fn a_home_whose_cards_have_no_route_does_not_look_healthy() {
    let mut data = data("ready", engine("environment:no_route"));
    let s = &mut data["snapshot"];
    s["todo"]["decide_now"] = json!([]);
    let cards = s["cards"].as_array_mut().unwrap();
    cards.retain(|c| c["card_id"] == CARD);
    let mock = MockEngine::from_json(&data.to_string()).unwrap();
    let mut home = Maedeup::from_snapshot(Some(mock.state()));
    assert!(!home.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    for width in [80, 100, 200] {
        let mut terminal = Terminal::new(TestBackend::new(width, 60)).unwrap();
        terminal.draw(|f| f.render_widget(&home, f.area())).unwrap();
        let shown = terminal.backend().to_string();
        assert!(!shown.contains(ko(T::NoBlocker)), "{shown}");
        let says =
            |l: &str| l.contains(ko(T::Blockers)) && l.contains("쓸 수 있는 모델 경로가 없음");
        assert!(shown.lines().any(says), "{shown}");
    }
}
