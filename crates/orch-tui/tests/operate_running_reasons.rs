//! Why a card of a running goal waits, retries or is on hold, and who acts next, on the Mock
//! engine (DESIGN.md §25.5, §26.2). A reason that the contract does not give is not guessed, and
//! a hold that changed never gets the answer meant for the old one.
//!
//! The harness is the one of `operate_running.rs`: a virtual clock and a counted wire.
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use orch_client::{ClientError, EngineClient};
use orch_contract::{
    ActionKind, ActionParams as P, ActionRequest, ActionResponse, Locale, MessageKey,
    PlainMessageRef, Snapshot, UxEvent,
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
        atomic::{AtomicBool, AtomicU8, Ordering::SeqCst},
    },
    thread,
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(20);
const OPERATE: u8 = 0;
const STOP_ONLY: u8 = 1;

#[derive(Default)]
struct Wire {
    /// Every call fails, as after the engine went away.
    down: AtomicBool,
    /// The next action reaches the engine but its answer is lost with the connection.
    lose_answer: AtomicBool,
    level: AtomicU8,
}

struct Client {
    mock: Arc<Mutex<MockEngine>>,
    wire: Arc<Wire>,
}

impl Client {
    fn mock(&self) -> Result<MutexGuard<'_, MockEngine>, ClientError> {
        if self.wire.down.load(SeqCst) {
            return Err(ClientError::Offline("test".into()));
        }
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
        let response = self.mock()?.act(request);
        if self.wire.lose_answer.swap(false, SeqCst) {
            self.wire.down.store(true, SeqCst);
            return Err(ClientError::Offline("test".into()));
        }
        response
    }
    fn query(&mut self, name: &str, args: &Value) -> Result<Value, ClientError> {
        self.mock()?.query(name, args)
    }
}

struct Rig {
    screen: Operate,
    mock: Arc<Mutex<MockEngine>>,
    wire: Arc<Wire>,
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
        let wire = Arc::new(Wire::default());
        wire.level.store(OPERATE, SeqCst);
        let shared = (Arc::clone(&mock), Arc::clone(&wire));
        let now = Instant::now();
        let screen = Operate::new(
            move || {
                let client = Client {
                    mock: Arc::clone(&shared.0),
                    wire: Arc::clone(&shared.1),
                };
                let mut link =
                    EngineLink::new(client).with_access(|c| match c.wire.level.load(SeqCst) {
                        OPERATE => LinkAccess::Operate { leased: false },
                        STOP_ONLY => LinkAccess::StopOnly,
                        _ => LinkAccess::ReadOnly,
                    });
                link.connect()?;
                link.watch_foreground(|_| Ok(()))
            },
            now,
        );
        let mut rig = Self {
            screen,
            mock,
            wire,
            now,
            size: (100, 50),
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

    fn state(&self) -> Snapshot {
        self.mock.lock().unwrap().state().clone()
    }

    fn advance(&mut self, seconds: f64) {
        self.mock.lock().unwrap().advance(seconds).unwrap();
    }
}

fn ko(text: T) -> &'static str {
    text.text(Locale::Ko)
}

fn mutate(data: &mut Value, change: &mut impl FnMut(&mut serde_json::Map<String, Value>)) {
    match data {
        Value::Object(map) => {
            change(map);
            map.values_mut().for_each(|v| mutate(v, change));
        }
        Value::Array(list) => list.iter_mut().for_each(|v| mutate(v, change)),
        _ => {}
    }
}

/// The line of the card list about this card.
fn line(shown: &str, card: &str) -> String {
    let list = [Locale::Ko, Locale::En].map(|l| shown.find(T::CardsNow.text(l)));
    let from = list.into_iter().flatten().next().expect("the card list");
    let rest = &shown[from..];
    // Without a row to act on, the first card is the selected one.
    let at = [format!("  {card} "), format!("▸ {card} ")]
        .iter()
        .find_map(|name| rest.find(name))
        .unwrap_or_else(|| panic!("no {card}:\n{shown}"));
    rest[at..].lines().next().unwrap().to_owned()
}

fn has(line: &str, texts: &[T]) {
    for text in texts {
        assert!(line.contains(ko(*text)), "no {text:?}: {line}");
    }
}

#[test]
fn each_card_says_its_state_its_reason_and_who_acts() {
    let mut r = Rig::start(&scenario("home_running"), 0.0);
    r.size = (200, 80);
    let (shown, s) = (r.draw(), r.state());
    let goal = r.screen.open_goal().map(str::to_owned);
    let of = |state: &str| {
        let found = s.cards.iter().find(|c| {
            Some(c.goal_id.as_str()) == goal.as_deref()
                && serde_json::to_value(c.state).unwrap() == json!(state)
        });
        found.map(|c| line(&shown, &c.card_id))
    };
    let mut seen = 0;
    for (state, texts) in [
        ("held", &[T::CardHeld, T::Why, T::YouDecide][..]),
        ("waiting_env", &[T::CardEnv, T::YouDecide]),
        ("judging", &[T::CardJudging, T::NoAsk]),
        ("waiting", &[T::CardWaiting, T::NotGiven, T::NoAsk]),
        ("running", &[T::CardRunning, T::NoAsk]),
    ] {
        if let Some(line) = of(state) {
            has(&line, texts);
            seen += 1;
        }
    }
    assert!(seen >= 3, "the scenario shows too little:\n{shown}");
}

/// The line of one card in `state` whose activity has this stage.
fn staged(locale: &str, state: &str, stage: &Value) -> String {
    let verb = match state {
        "ready" => "waiting_env",
        _ => "checking",
    };
    let mut data = scenario("home_running");
    let mut id = None;
    mutate(&mut data["snapshot"], &mut |map| {
        if map.contains_key("locale") {
            map.insert("locale".into(), json!(locale));
        }
        if map.get("state") == Some(&json!("checking")) && map.contains_key("lineage_id") {
            id = map["card_id"].as_str().map(str::to_owned);
            map.insert("state".into(), json!(state));
            map.insert(
                "activity".into(),
                json!({"at": 1.0, "verb": verb, "object": null, "stage": stage,
                    "idle_s": 0, "tool_calls": 0}),
            );
        }
    });
    let mut r = Rig::start(&data, 0.0);
    r.size = (200, 80);
    line(&r.draw(), &id.expect("a card being checked"))
}

#[test]
fn a_stage_that_says_the_state_again_is_shown_once() {
    for (state, stage, name) in [
        ("checking", "stage.checking", T::CardChecking),
        ("red_check", "stage.checking", T::CardRedCheck),
        ("judging", "stage.judging", T::CardJudging),
        ("queued", "stage.queued", T::CardQueued),
        ("merging", "stage.merging", T::CardMerging),
        ("waiting_env", "stage.waiting_env", T::CardEnv),
    ] {
        for (tag, locale) in [("ko", Locale::Ko), ("en", Locale::En)] {
            let shown = staged(tag, state, &json!({"key": stage, "args": {}}));
            assert!(shown.contains(name.text(locale)), "{shown}");
            assert_eq!(shown, staged(tag, state, &Value::Null));
        }
    }
}

/// The first card on a new main waits for its full test. That is the reason, so none is missing.
#[test]
fn a_ready_card_that_something_is_prepared_for_misses_no_reason() {
    let stage = json!({"key": "stage.waiting_env", "args": {}});
    let shown = staged("ko", "ready", &stage);
    let none = T::NotGiven.text(Locale::Ko);
    assert!(
        shown.contains("실행 환경 준비 대기 중") && !shown.contains(none),
        "{shown}"
    );
}

#[test]
fn a_stage_that_tells_more_than_the_state_stays() {
    for (tag, expected) in [
        (
            "ko",
            ["병합 중 · 병합 전 다시 검사 중", " · 검사 중 · 3/5 · "],
        ),
        (
            "en",
            [
                "merging · Rechecking before the merge",
                " · Running checks · 3/5 · ",
            ],
        ),
    ] {
        let recheck = json!({"key": "stage.merge_recheck", "args": {}});
        let shown = staged(tag, "merging", &recheck);
        assert!(shown.contains(expected[0]), "{shown}");
        let progress = json!({"key": "stage.check_progress", "args": {"done": 3, "total": 5}});
        let shown = staged(tag, "checking", &progress);
        assert!(shown.contains(expected[1]), "{shown}");
        // The count stands in the place of the state's own words.
        for twice in ["검사 중 · 검사 중", "checking · "] {
            assert!(!shown.contains(twice), "{shown}");
        }
    }
}

#[test]
fn a_reason_that_is_not_given_is_not_guessed() {
    let mut data = scenario("home_running");
    mutate(&mut data, &mut |map| {
        if map.contains_key("lineage_id") && map.contains_key("activity") {
            map.insert("activity".into(), Value::Null);
        }
    });
    let engine = &mut data["snapshot"]["engine"];
    engine["state"] = json!("paused");
    engine["paused_reason"] = json!("something_new");
    let mut r = Rig::start(&data, 0.0);
    r.size = (200, 80);
    let shown = r.draw();
    let engine = shown.lines().find(|l| l.contains(ko(T::EnginePaused)));
    has(engine.unwrap(), &[T::NotGiven]);
    assert!(!shown.contains("something_new"));
    let s = r.state();
    let goal = r.screen.open_goal().map(str::to_owned);
    let mut seen = 0;
    let running = s.cards.iter().filter(|c| {
        Some(c.goal_id.as_str()) == goal.as_deref() && c.state == orch_contract::CardState::Running
    });
    for card in running {
        has(&line(&shown, &card.card_id), &[T::NotGiven]);
        seen += 1;
    }
    assert!(seen > 0);
}

#[test]
fn the_engine_names_a_lost_lease_and_a_persons_stop() {
    let mut r = Rig::start(&scenario("recovery_lease_lost"), 0.0);
    has(&r.draw(), &[T::EnginePaused, T::WhyLease]);
    let mut r = Rig::start(&scenario("home_stopped"), 0.0);
    r.size = (200, 80);
    let shown = r.draw();
    has(&shown, &[T::StopScope]);
    // The stop names this card, so its reason is known and the person can lift it.
    let stopped = line(&shown, "C00024");
    has(&stopped, &[T::CardStopped, T::YouDecide]);
    assert!(!stopped.contains(ko(T::NotGiven)));
}

#[test]
fn the_stopped_scope_is_said_in_words() {
    let mut data = scenario("home_stopped");
    let since = data["snapshot"]["at"].clone();
    let route = "claude.claude_plan.default.high";
    let rows = [
        ("all", None),
        ("offering", Some(route)),
        ("vendor", Some("anthropic")),
        ("card", Some("C00024")),
        ("repo", Some("R1")),
        // Scopes of a newer engine.
        ("harness", Some("claude")),
        ("queue", None),
    ];
    data["snapshot"]["engine"]["stops"] = rows
        .iter()
        .map(|(scope, target)| {
            json!({"scope": scope, "targets": Vec::from_iter(target), "since": since})
        })
        .collect();
    let mut r = Rig::start(&data, 0.0);
    r.size = (200, 80);
    let shown = r.draw();
    let head = format!("{}: ", ko(T::StopScope));
    let stops: Vec<_> = shown.lines().filter_map(|l| l.split_once(&head)).collect();
    let stops: Vec<_> = stops.iter().map(|(_, what)| what.trim()).collect();
    let name = format!("claude · {} · high", ko(T::RouteDefault));
    let route = ko(T::StopRoute).replace("{name}", &name);
    let vendor = ko(T::StopVendor).replace("{name}", "Anthropic");
    let repo = ko(T::StopRepo).replace("{name}", "R1");
    assert_eq!(
        stops,
        [
            ko(T::StopScopeAll),
            &route,
            &vendor,
            "C00024",
            &repo,
            "harness claude",
            "queue"
        ]
    );
}

#[test]
fn the_row_of_a_stop_names_it_as_the_line_above_does() {
    let route = "claude.claude_plan.default.high";
    let name = format!("claude · {} · high", ko(T::RouteDefault));
    for (scope, target, text, name) in [
        ("offering", route, T::StopRoute, &*name),
        ("vendor", "google", T::StopVendor, "Google"),
    ] {
        let mut data = scenario("home_stopped");
        data["script"] = json!([]);
        let stop = &mut data["snapshot"]["engine"]["stops"][0];
        (stop["scope"], stop["targets"]) = (json!(scope), json!([target]));
        let row = &mut data["snapshot"]["todo"]["decide_now"][0];
        row["item_id"] = json!(format!("resume_scope:{target}"));
        row["target"] = Value::Null;
        let mut r = Rig::start(&data, 0.0);
        r.size = (200, 80);
        let shown = r.draw();
        let name = ko(text).replace("{name}", name);
        assert_eq!(shown.matches(&name).count(), 2, "{shown}");
        assert!(!shown.contains(target), "{shown}");
    }
}

#[test]
fn a_hold_names_the_models_that_tried_and_the_routes_to_choose() {
    let data = scenario("hold_three_strikes").to_string();
    let data = data.replace("offering-a", "claude.claude_plan.default.high");
    let data = data.replace("offering-b", "agy.google_plan.default.high");
    let data = data.replace("offering-c", "claude.claude_plan.alt_tier.high");
    let mut data: Value = serde_json::from_str(&data).unwrap();
    let attempts = data["queries"]["diagnosis"]["attempts"].as_array_mut();
    let attempts = attempts.unwrap();
    for attempt in attempts.iter_mut() {
        attempt["model"]["alias"] = json!("default");
    }
    let count = attempts.len();
    let mut r = Rig::start(&data, 13.0);
    r.size = (200, 80);
    r.diagnose();
    let shown = r.draw();
    let tried = tries(&shown);
    let named = tried.iter().filter(|line| line.contains("model-"));
    assert_eq!(named.count(), count, "{tried:?}");
    assert!(!tried.join("").contains("default"), "{tried:?}");
    let (main, second) = (ko(T::RouteDefault), ko(T::RouteAltTier));
    for name in [
        format!("claude · {main} · high · Anthropic"),
        format!("claude · {second} · high · Anthropic"),
        format!("agy · {main} · high · Google"),
    ] {
        assert!(shown.contains(&name), "{name}\n{shown}");
    }
}

#[test]
fn a_retry_and_a_limit_are_told_apart_without_a_promise() {
    for (verb, text) in [
        ("retrying", T::DoRetry),
        ("waiting_limit", T::DoLimit),
        ("idle", T::DoIdle),
    ] {
        let mut data = scenario("home_running");
        mutate(&mut data["snapshot"], &mut |map| {
            if map.contains_key("tool_calls") {
                map.insert("verb".into(), json!(verb));
            }
        });
        let mut r = Rig::start(&data, 0.0);
        r.size = (200, 80);
        let (shown, s) = (r.draw(), r.state());
        let goal = r.screen.open_goal().map(str::to_owned);
        let card = s
            .cards
            .iter()
            .find(|c| {
                Some(c.goal_id.as_str()) == goal.as_deref()
                    && c.state == orch_contract::CardState::Running
                    && c.activity.is_some()
            })
            .unwrap();
        has(&line(&shown, &card.card_id), &[text, T::NoAsk]);
    }
}

/// `hold_blocked` with another kind of hold, and with or without its row.
fn held(kind: &str, row: bool) -> Value {
    let mut data = scenario("hold_blocked");
    mutate(&mut data, &mut |map| {
        if map.contains_key("hold_kind") {
            map.insert("hold_kind".into(), json!(kind));
        }
    });
    if !row {
        let script = data["script"].as_array_mut().unwrap();
        script.retain(|s| s["event"]["kind"] != "todo_upsert");
    }
    data
}

#[test]
fn a_hold_without_a_row_is_still_explained_and_answers_nothing() {
    for (kind, text) in [
        ("card_problem", T::HeldCard),
        ("strikes", T::HeldStrikes),
        ("blocked", T::HeldBlocked),
        ("infra", T::HeldInfra),
        ("overlap", T::HeldOverlap),
        ("human_undo", T::HeldUndo),
        ("one_way", T::HeldOneWay),
    ] {
        let mut r = Rig::start(&held(kind, false), 16.0);
        r.size = (200, 80);
        let shown = r.draw();
        has(&line(&shown, "C00012"), &[T::CardHeld, text, T::NoAsk]);
        for c in ['1', '2', '3', '4', '5', 'x', 'd', 'r'] {
            r.key(c);
            r.settle();
        }
        r.enter();
        assert!(r.sent().is_empty(), "{kind}");
    }
}

#[test]
fn a_decision_this_page_cannot_send_is_not_one_that_waits_here() {
    // The only rows are package requests that do not say what a yes or a no is.
    let mut data = scenario("package_request_review");
    data["responses"] = json!([]);
    mutate(&mut data, &mut |map| {
        if map.get("action") == Some(&json!("package_decide")) {
            map.insert("params".into(), json!([]));
        }
    });
    let mut mock = MockEngine::from_json(&data.to_string()).unwrap();
    mock.play_to_end().unwrap();
    let rows = mock.state().todo.decide_now.len();
    assert!(rows > 0);
    let mut r = Rig::start(&data, 60.0);
    r.size = (200, 80);
    let shown = r.draw();
    has(&shown, &[T::ViewOnly, T::NothingToDecide]);
    assert!(!shown.contains(ko(T::YouDecide)));
    // It did not open by itself either: nothing on it waits for an answer.
    r.press(KeyCode::Esc);
    assert!(!r.draw().contains(ko(T::WaitDecision)));
    assert!(r.sent().is_empty());
}

#[test]
fn a_row_whose_only_key_names_two_actions_is_not_a_decision() {
    let mut data = scenario("home_stopped");
    let row = &mut data["snapshot"]["todo"]["decide_now"][0];
    assert_eq!(row["item_id"], "resume_scope:C00024");
    let twin = row["actions"][0].clone();
    row["actions"].as_array_mut().unwrap().push(twin);
    let mut r = Rig::start(&data, 0.0);
    if r.screen.open_goal().is_none() {
        r.key('g');
        r.settle();
    }
    r.size = (200, 80);
    let shown = r.draw();
    has(&shown, &[T::ViewOnly, T::NothingToDecide]);
    has(&line(&shown, "C00024"), &[T::SeeOnly]);
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::Unsupported));
    assert!(r.sent().is_empty());
}

/// Several cards that a person stopped. The engine gives all their rows the same title.
#[test]
fn each_row_that_resumes_names_what_its_key_resumes() {
    let ids = ["C00022", "C00024", "C00025"];
    let mut data = scenario("home_stopped");
    let row = data["snapshot"]["todo"]["decide_now"][0].to_string();
    let rows = ids.map(|id| serde_json::from_str::<Value>(&row.replace("C00024", id)).unwrap());
    data["snapshot"]["todo"]["decide_now"] = json!(rows);
    data["snapshot"]["engine"]["stops"][0]["targets"] = json!(ids);
    data["responses"] = json!([]);
    mutate(&mut data, &mut |map| {
        if ids.iter().any(|id| map.get("card_id") == Some(&json!(id))) && map.contains_key("state")
        {
            map.insert("state".into(), json!("stopped"));
        }
    });
    for (n, id) in ids.into_iter().enumerate() {
        let mut r = Rig::start(&data, 0.0);
        for _ in 0..n {
            r.press(KeyCode::Down);
        }
        r.settle();
        let shown = r.draw();
        let selected = shown.lines().find(|line| line.contains('▸')).unwrap();
        assert!(selected.contains(id), "{selected}");
        r.enter();
        r.until("the request", |r| !r.sent().is_empty());
        let sent = r.sent();
        assert!(
            matches!(&sent[..], [one] if matches!(&one.params,
                P::Resume { scope, target: Some(card) } if scope == "card" && card == id)),
            "{sent:?}"
        );
    }
}

/// A stop without a card: the engine's list of stops is all that names it.
#[test]
fn a_stopped_model_is_named_only_while_it_is_the_only_one() {
    for (targets, named) in [
        (json!(["model-a"]), true),
        (json!(["model-a", "model-b"]), false),
    ] {
        let mut data = scenario("home_stopped");
        let row = &mut data["snapshot"]["todo"]["decide_now"][0];
        row["item_id"] = json!("resume_scope:model-a");
        row["target"] = json!(null);
        let stop = &mut data["snapshot"]["engine"]["stops"][0];
        stop["scope"] = json!("offering");
        stop["targets"] = targets;
        data["responses"] = json!([]);
        let mut r = Rig::start(&data, 0.0);
        let shown = r.draw();
        let selected = shown.lines().find(|line| line.contains('▸')).unwrap();
        assert_eq!(selected.contains("model-a"), named, "{selected}");
        r.enter();
        if named {
            r.until("the request", |r| !r.sent().is_empty());
            let sent = r.sent();
            assert!(matches!(&sent[0].params,
                P::Resume { target: Some(id), .. } if id == "model-a"));
        } else {
            assert_eq!(r.screen.notice(), Some(T::Unsupported));
            assert!(r.sent().is_empty());
        }
    }
}

/// `p` pauses the queue and `f` writes feedback on every row, so a row that puts one of its own
/// actions there must not promise it.
#[test]
fn a_key_of_the_page_is_not_shown_beside_a_rows_choice() {
    for key in ["p", "f"] {
        let mut data = scenario("home_stopped");
        let row = &mut data["snapshot"]["todo"]["decide_now"][0];
        row["actions"][0]["key"] = json!(key);
        let mut r = Rig::start(&data, 0.0);
        r.size = (200, 80);
        let shown = r.draw();
        has(&shown, &[T::ViewOnly, T::NothingToDecide]);
        let mut below = shown.lines().skip_while(|line| !line.contains('▸')).skip(1);
        let choice = below.next().unwrap().trim();
        has(choice, &[T::Unsupported]);
        assert!(!choice.starts_with(&format!("{key} ")), "{choice}");
        r.key(key.chars().next().unwrap());
        r.settle();
        let resumed = |q: &ActionRequest| matches!(q.params, P::Resume { .. });
        assert!(!r.sent().iter().any(resumed), "{:?}", r.sent());
    }
}

#[test]
fn only_failed_work_and_a_failed_review_look_like_the_works_failure() {
    let mut failures = Vec::new();
    for outcome in [
        "succeeded",
        "task_fail",
        "verifier_fail",
        "verifier_error",
        "quota_exhausted",
        "billing_blocked",
        "auth_invalid",
        "model_unavailable",
        "harness_drift",
        "transient",
        "timeout_infra",
        "superseded",
        "commander_check_fail",
        "resource_pressure",
        "resource_leak",
        "policy_block",
        "negative_result",
    ] {
        let mut data = scenario("hold_blocked");
        let attempts = data["queries"]["diagnosis"]["attempts"].as_array_mut();
        attempts.unwrap()[0]["outcome"] = json!(outcome);
        let mut r = Rig::start(&data, 16.0);
        r.size = (200, 80);
        r.diagnose();
        let shown = r.draw();
        let mut lines = shown.lines().map(str::trim);
        lines.find(|line| *line == ko(T::Tries)).unwrap();
        let first = lines.next().unwrap();
        assert!(!first.contains(ko(T::NotGiven)), "{outcome}: {first}");
        if first.contains('✗') {
            failures.push(outcome);
        }
        // The card is on hold: no way that a run ended is shown as a success.
        assert!(!first.contains('✓'), "{outcome}: {first}");
        let normal = first.contains(ko(T::EndSucceeded));
        assert_eq!(normal, outcome == "succeeded", "{first}");
    }
    assert_eq!(failures, ["task_fail", "verifier_fail"]);
}

#[test]
fn an_empty_part_of_a_diagnosis_is_not_shown_as_nothing_wrong() {
    let mut data = scenario("hold_blocked");
    let d = &mut data["queries"]["diagnosis"];
    d["judge_notes"] = json!([]);
    d["log_tail"] = json!([]);
    d["diff"]["files"] = json!([]);
    d["diff"]["truncated"] = json!(false);
    let mut r = Rig::start(&data, 16.0);
    r.size = (200, 80);
    r.diagnose();
    let shown = r.draw();
    assert!(shown.matches(ko(T::NotGiven)).count() >= 3, "{shown}");
}

/// What happened to the hold on the page behind the person's back.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Behind {
    Version,
    OtherCard,
    Gone,
    Reconnected,
}

/// Swap the drawn hold, press every key at once, and count what the engine got.
fn press_on_an_old_hold(behind: Behind) {
    for code in ['1', '2', '3', '4', '5', '\n'] {
        let mut data = scenario("hold_blocked");
        let script = data["script"].as_array_mut().unwrap();
        let row = script
            .iter()
            .find(|s| s["event"]["kind"] == "todo_upsert")
            .unwrap()
            .clone();
        let mut later = vec![row.clone()];
        match behind {
            Behind::Version | Behind::Reconnected => {
                later[0]["event"]["item"]["version"] = json!(2);
            }
            Behind::Gone | Behind::OtherCard => {
                later[0]["event"] = json!({"kind": "todo_removed", "item_id": "unhold:C00012"});
            }
        }
        if behind == Behind::OtherCard {
            let mut other = row.clone();
            let item = &mut other["event"]["item"];
            item["item_id"] = json!("unhold:C00013");
            item["target"]["id"] = json!("C00013");
            later.push(other);
        }
        for mut step in later {
            step["after_s"] = json!(30.0);
            script.push(step);
        }
        let mut r = Rig::start(&data, 16.0);
        r.diagnose();
        if behind == Behind::Reconnected {
            r.wire.down.store(true, SeqCst);
            r.until("the loss", |r| !r.screen.connected());
        }
        r.advance(20.0);
        // The link knows the new hold before the screen draws it.
        thread::sleep(Duration::from_millis(550));
        let press = |r: &mut Rig| match code {
            '\n' => r.enter(),
            c => r.key(c),
        };
        press(&mut r);
        press(&mut r);
        if behind == Behind::Reconnected {
            r.wire.down.store(false, SeqCst);
            r.until("the connection", |r| r.screen.connected());
            press(&mut r);
        }
        r.draw();
        press(&mut r);
        assert!(r.sent().is_empty(), "{behind:?} {code:?}: {:?}", r.sent());
    }
}

#[test]
fn an_answer_to_an_older_version_of_a_hold_is_never_sent() {
    press_on_an_old_hold(Behind::Version);
}

#[test]
fn an_answer_is_never_sent_to_the_hold_of_another_card() {
    press_on_an_old_hold(Behind::OtherCard);
}

#[test]
fn an_answer_to_a_hold_that_is_gone_is_never_sent() {
    press_on_an_old_hold(Behind::Gone);
}

#[test]
fn an_answer_is_never_sent_right_after_a_reconnection() {
    press_on_an_old_hold(Behind::Reconnected);
}

/// After the new version was read, one press sends one request, for that version.
#[test]
fn the_hold_that_was_read_again_gets_exactly_one_answer() {
    let mut data = scenario("hold_blocked");
    let script = data["script"].as_array_mut().unwrap();
    let mut newer = script
        .iter()
        .find(|s| s["event"]["kind"] == "todo_upsert")
        .unwrap()
        .clone();
    newer["after_s"] = json!(30.0);
    newer["event"]["item"]["version"] = json!(2);
    script.push(newer);
    let mut r = Rig::start(&data, 16.0);
    r.diagnose();
    r.wire.down.store(true, SeqCst);
    r.until("the loss", |r| !r.screen.connected());
    r.advance(20.0);
    r.wire.down.store(false, SeqCst);
    r.until("the connection", |r| r.screen.connected());
    r.until_shown(ko(T::Tries));
    r.settle();
    r.settle();
    r.key('3');
    r.key('3');
    r.until_shown(ko(T::KeysDialog));
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].action, ActionKind::HoldSkipCard);
    assert_eq!(sent[0].expect.item_version, Some(2));
    assert!(matches!(&sent[0].params, P::HoldSkipCard { card_id } if card_id == "C00012"));
}

#[test]
fn a_confirmation_does_not_outlive_its_connection() {
    let mut r = Rig::start(&scenario("hold_blocked"), 16.0);
    r.diagnose();
    r.key('3');
    r.until_shown(ko(T::KeysDialog));
    r.settle();
    r.wire.down.store(true, SeqCst);
    r.until("the loss", |r| !r.screen.connected());
    r.enter();
    r.wire.down.store(false, SeqCst);
    r.until("the connection", |r| r.screen.connected());
    r.enter();
    r.draw();
    r.enter();
    let kinds: Vec<_> = r.sent().iter().map(|q| q.action).collect();
    assert_eq!(kinds, [ActionKind::HoldSkipCard]);
}

fn wording(key: MessageKey) -> String {
    let label = PlainMessageRef {
        key,
        args: Default::default(),
    };
    let parts = orch_tui::i18n::label(Locale::Ko, &label).unwrap();
    parts
        .iter()
        .map(|part| match part {
            orch_tui::i18n::Part::Literal(text) => *text,
            other => panic!("{other:?}"),
        })
        .collect()
}

/// The rows of the open diagnosis that name an action of the hold, each with the key it shows.
fn menu(shown: &str, labels: &[MessageKey]) -> Vec<(MessageKey, Option<char>)> {
    let mut rows = Vec::new();
    for line in shown.lines() {
        for label in labels {
            let Some((before, _)) = line.split_once(&wording(*label)) else {
                continue;
            };
            let key = before.chars().find(char::is_ascii_digit);
            rows.push((*label, key));
        }
    }
    rows
}

#[test]
fn a_number_stands_beside_the_one_choice_of_a_hold_that_it_runs() {
    use MessageKey as K;
    let labels = [
        K::ActionHoldRetryHintLabel,
        K::ActionHoldRetryRouteLabel,
        K::ActionHoldEditCardLabel,
        K::ActionHoldSkipCardLabel,
        K::ActionHoldOpenWorkspaceLabel,
        K::ActionHoldAskAiLabel,
    ];
    let mut r = Rig::start(&scenario("hold_blocked"), 16.0);
    r.size = (200, 80);
    r.diagnose();
    let rows = menu(&r.draw(), &labels);
    // Every choice is still listed, with one row for each route.
    for label in labels {
        assert!(rows.iter().any(|(l, _)| *l == label), "no {label:?}");
    }
    let mut keys: Vec<char> = rows.iter().filter_map(|(_, key)| *key).collect();
    let all = keys.len();
    keys.sort_unstable();
    keys.dedup();
    assert_eq!(keys.len(), all, "a number twice: {rows:?}");
    let key_of = |label: K| rows.iter().find(|(l, _)| *l == label).unwrap().1;
    // The engine gives `3` to editing too, which has the key of the editor: `3` runs the other.
    assert_eq!(key_of(K::ActionHoldEditCardLabel), None);
    let edit = format!("v  {}", wording(K::ActionHoldEditCardLabel));
    assert!(r.draw().contains(&edit), "{}", r.draw());
    assert_eq!(key_of(K::ActionHoldSkipCardLabel), Some('3'));
    assert_eq!(key_of(K::ActionHoldOpenWorkspaceLabel), Some('4'));
    // The page says how to pick a row with no number.
    let shown = r.draw();
    assert!(!shown.contains(ko(T::Unsupported)), "{shown}");
    assert!(shown.contains(ko(T::KeysHold)), "{shown}");
    // Each route has the key `2`, so that key alone picks none of them.
    r.key('2');
    assert_eq!(r.screen.notice(), Some(T::PickAnswer));
    assert!(r.sent().is_empty());
}

/// The answer of an AI about a hold comes later. It stands under a title that calls it a guess,
/// and nothing it says is sent.
#[test]
fn an_ai_asked_about_a_hold_gives_a_guess_and_no_action() {
    let mut r = Rig::start(&scenario("s4_ask_ai_explain"), 0.0);
    r.size = (200, 80);
    r.diagnose();
    assert!(!r.draw().contains(ko(T::AiGuess)));
    assert!(r.sent().is_empty());
    r.key('5');
    r.until_shown(ko(T::AiHint));
    r.settle();
    let shown = r.draw();
    let at = |text: &str| {
        let missing = || panic!("no {text:?}:\n{shown}");
        shown.find(text).unwrap_or_else(missing)
    };
    assert!(at(ko(T::AiGuess)) < at("작업자는 명세와 수락 테스트가 어긋난다고"));
    assert!(at(ko(T::AiHint)) < at("명세대로 모르는 열은 거절하세요"));
    let sent = r.sent();
    assert!(
        matches!(sent.as_slice(), [ask] if matches!(ask.params, P::HoldAskAi { .. })),
        "{sent:?}"
    );
    let state = r.state();
    let card = state.cards.iter().find(|c| c.card_id == "C00012");
    assert_eq!(card.unwrap().state, orch_contract::CardState::Held);
}

/// §25.5: the suggestion waits in the hint box with its mark, and only what the person made of
/// it goes out.
#[test]
fn a_suggested_hint_is_changed_by_the_person_before_it_is_sent() {
    let mut r = Rig::start(&scenario("s4_ask_ai_explain"), 0.0);
    r.size = (200, 80);
    r.diagnose();
    r.key('5');
    r.until_shown(ko(T::AiHint));
    r.settle();
    r.key('1');
    r.settle();
    assert!(r.draw().contains(ko(T::AiBased)));
    r.press(KeyCode::Enter);
    assert_eq!(r.screen.notice(), Some(T::EditFirst));
    assert_eq!(r.sent().len(), 1, "only the question");
    for c in " 날짜도요.".chars() {
        r.key(c);
    }
    r.settle();
    r.press(KeyCode::Enter);
    r.until_shown(ko(T::HumanOnly));
    let sent = r.sent();
    let P::HoldRetryHint { hint, .. } = &sent[1].params else {
        panic!("{sent:?}")
    };
    assert!(hint.starts_with(ko(T::AiBased)) && hint.ends_with(" 날짜도요."));
    assert!(hint.contains("명세대로 모르는 열은 거절하세요"), "{hint}");
}

#[test]
fn a_route_keeps_its_number_when_it_is_the_only_one() {
    for routes in [1, 2] {
        let mut data = scenario("hold_blocked");
        let d = &mut data["queries"]["diagnosis"];
        d["routes"].as_array_mut().unwrap().truncate(routes);
        d["recommended_route"] = Value::Null;
        let mut r = Rig::start(&data, 16.0);
        r.size = (200, 80);
        r.diagnose();
        let rows = menu(&r.draw(), &[MessageKey::ActionHoldRetryRouteLabel]);
        assert_eq!(rows.len(), routes);
        let shown = rows.iter().all(|(_, key)| *key == Some('2'));
        assert_eq!(shown, routes == 1, "{rows:?}");
    }
}

#[test]
fn enter_is_named_only_beside_the_choice_it_would_run() {
    let mut r = Rig::start(&scenario("s4_premise_amendment_weaken"), 601.0);
    r.size = (200, 80);
    // Enter on the list accepts the plan at once; `d` opens the diagnosis.
    r.key('d');
    r.until_shown(ko(T::Tries));
    r.settle();
    let accept = wording(MessageKey::ActionHoldAcceptReplanLabel);
    let named = |shown: &str| {
        let line = shown.lines().find(|l| l.contains(&accept)).unwrap();
        line.split_once(&accept).unwrap().0.contains("enter")
    };
    assert!(named(&r.draw()));
    r.press(KeyCode::Down);
    r.settle();
    assert!(!named(&r.draw()));
    assert!(r.sent().is_empty());
}

/// The labels of the actions that go out at once when their key is pressed.
fn runs(r: &Rig) -> Option<MessageKey> {
    let sent = r.sent();
    assert!(sent.len() <= 1, "{sent:?}");
    sent.first().map(|request| match request.params {
        P::HoldSkipCard { .. } => MessageKey::ActionHoldSkipCardLabel,
        P::HoldOpenWorkspace { .. } => MessageKey::ActionHoldOpenWorkspaceLabel,
        P::HoldWorkspaceDone { .. } => MessageKey::ActionHoldWorkspaceDoneLabel,
        ref other => panic!("{other:?}"),
    })
}

#[test]
fn a_number_runs_its_own_choice_in_any_order_and_with_any_choice_missing() {
    use MessageKey as K;
    let labels = [
        ("hold_edit_card", K::ActionHoldEditCardLabel),
        ("hold_skip_card", K::ActionHoldSkipCardLabel),
        ("hold_open_workspace", K::ActionHoldOpenWorkspaceLabel),
        ("hold_workspace_done", K::ActionHoldWorkspaceDoneLabel),
    ];
    let of = |name: &str| labels.iter().find(|(n, _)| *n == name).unwrap().1;
    let (edit, skip) = ("hold_edit_card", "hold_skip_card");
    let (open, done) = ("hold_open_workspace", "hold_workspace_done");
    for sent in [
        &[edit, skip, open, done][..],
        &[done, open, skip, edit],
        &[open, skip, done, edit],
        &[skip, open],
        &[edit, done],
        &[edit],
        &[done, skip],
    ] {
        let mut data = scenario("hold_blocked");
        let actions = data["queries"]["diagnosis"]["actions"]
            .as_array_mut()
            .unwrap();
        let all = std::mem::take(actions);
        for name in sent {
            let found = all.iter().find(|a| a["action"] == *name).unwrap();
            actions.push(found.clone());
        }
        for key in ['3', '4'] {
            let mut r = Rig::start(&data, 16.0);
            r.size = (200, 80);
            r.diagnose();
            let rows = menu(&r.draw(), &labels.map(|(_, label)| label));
            // Behind the choice that opens the folder, handing it back is only the next step.
            let next = |label: &K| *label == of(done) && sent.contains(&open);
            let rows: Vec<_> = rows.into_iter().filter(|(l, _)| !next(l)).collect();
            let listed = sent.iter().map(|name| of(name));
            let listed: Vec<_> = listed.filter(|label| !next(label)).collect();
            assert_eq!(rows.iter().map(|(l, _)| *l).collect::<Vec<_>>(), listed);
            let numbered: Vec<_> = rows.iter().filter(|(_, k)| *k == Some(key)).collect();
            assert!(numbered.len() <= 1, "{sent:?}: {rows:?}");
            r.key(key);
            r.until("the answer", |r| !r.screen.busy());
            r.settle();
            // Editing has no number: `v` opens the editor. A fix waits for its note.
            let named = numbered.first().map(|(label, _)| *label);
            assert_eq!(
                runs(&r),
                named.filter(|label| ![of(edit), of(done)].contains(label)),
                "{sent:?} {key}: {rows:?}"
            );
        }
    }
}

/// The attempts that the open diagnosis lists, one line each.
fn tries(shown: &str) -> Vec<String> {
    let mut lines = shown.lines().map(str::trim);
    lines.find(|line| *line == ko(T::Tries)).unwrap();
    lines
        .take_while(|line| *line != ko(T::JudgeNotes))
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_run_that_ended_normally_is_no_success_on_any_hold() {
    // The scenario has failed work and then the run of the worker that reported the block.
    for (kind, outcomes) in [
        ("blocked", ["task_fail", "succeeded"]),
        ("blocked", ["succeeded", "succeeded"]),
        ("strikes", ["succeeded", "verifier_fail"]),
        ("infra", ["timeout_infra", "succeeded"]),
        ("human_undo", ["negative_result", "succeeded"]),
    ] {
        let mut data = held(kind, true);
        let attempts = data["queries"]["diagnosis"]["attempts"]
            .as_array_mut()
            .unwrap();
        assert_eq!(attempts.len(), outcomes.len());
        for (attempt, outcome) in attempts.iter_mut().zip(outcomes) {
            attempt["outcome"] = json!(outcome);
        }
        let mut r = Rig::start(&data, 16.0);
        r.size = (200, 80);
        r.diagnose();
        let lines = tries(&r.draw());
        for (line, outcome) in lines.iter().zip(outcomes) {
            let (mark, text) = match outcome {
                "succeeded" => ("–", T::EndSucceeded),
                "task_fail" => ("✗", T::EndTaskFail),
                "verifier_fail" => ("✗", T::EndVerifierFail),
                "timeout_infra" => ("–", T::EndTimeoutInfra),
                _ => ("–", T::EndNegativeResult),
            };
            assert!(line.starts_with(mark), "{kind}: {line}");
            assert!(line.contains(ko(text)), "{kind}: {line}");
        }
    }
}
