//! A person at the operating screen, with the Mock engine behind a wire that can fail.
//!
//! The screen's clock is virtual, so the guards against repeated keys need no real delay. The
//! subscription runs on its own thread; `Rig::until` waits for its result, never for a time.
#![allow(dead_code)]
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use orch_client::{ClientError, EngineClient};
use orch_contract::{
    ActionKind, ActionRequest, ActionResponse, ActionStatus, GoalPhase, Locale, Snapshot, UxEvent,
};
use orch_mock::{MockEngine, scenario_dir};
use orch_tui::{
    i18n::ScreenText as T,
    link::{EngineLink, ForegroundWatch, LinkAccess, LinkError},
    maedeup::operate::Operate,
};
use ratatui::{Terminal, backend::TestBackend};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicUsize, Ordering::SeqCst},
    },
    thread,
    time::{Duration, Instant},
};

pub const LIMIT: Duration = Duration::from_secs(20);
pub const OPERATE: u8 = 0;
pub const STOP_ONLY: u8 = 1;
pub const READ_ONLY: u8 = 2;

/// What becomes of the next action, for [`Wire::fate`].
pub const RUN: u8 = 0;
/// The engine runs it, but its answer comes too late.
pub const LATE: u8 = 1;
/// It is lost, and so is any answer.
pub const DROP: u8 = 2;
/// The engine says that it is busy.
pub const BUSY: u8 = 3;
/// The engine takes it and has done nothing yet.
pub const ACCEPT: u8 = 4;
/// The client cannot hand it over: the engine never gets it.
pub const UNSENT: u8 = 5;

#[derive(Default)]
pub struct Wire {
    /// Every call fails, as after the engine went away.
    pub down: AtomicBool,
    /// The next action reaches the engine but its answer is lost with the connection.
    pub lose_answer: AtomicBool,
    /// Answers arrive, but no event does: the feed is behind.
    pub hold_events: AtomicBool,
    pub fate: AtomicU8,
    /// An action other than a stop waits for its answer until this is cleared.
    pub hold_answer: AtomicBool,
    pub waiting: AtomicBool,
    pub hellos: AtomicUsize,
    pub level: AtomicU8,
    pub polls: AtomicUsize,
    /// The link has everything up to this event. It asked for what comes after it.
    pub has: AtomicI64,
    /// Calls that failed because of `down`.
    pub refused: AtomicUsize,
    /// What a lookup answers from now on, in the place of the scenario's answer.
    pub answers: Mutex<BTreeMap<String, Value>>,
    /// The lookup whose answer comes too late.
    pub slow: Mutex<Option<&'static str>>,
    /// Every lookup that reached the engine.
    pub lookups: Mutex<Vec<String>>,
}

pub struct Client {
    mock: Arc<Mutex<MockEngine>>,
    wire: Arc<Wire>,
}

impl Client {
    pub fn mock(&self) -> Result<MutexGuard<'_, MockEngine>, ClientError> {
        if self.wire.down.load(SeqCst) {
            self.wire.refused.fetch_add(1, SeqCst);
            return Err(ClientError::Offline("test".into()));
        }
        Ok(self.mock.lock().unwrap())
    }
}

impl Client {
    fn wait(&self, request: &ActionRequest) {
        if request.action() != ActionKind::Stop {
            let end = Instant::now() + LIMIT;
            while self.wire.hold_answer.load(SeqCst) {
                self.wire.waiting.store(true, SeqCst);
                assert!(Instant::now() < end, "the answer was never released");
                thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

impl EngineClient for Client {
    fn hello(&mut self) -> Result<String, ClientError> {
        self.wire.hellos.fetch_add(1, SeqCst);
        self.wire.has.store(-1, SeqCst);
        self.mock()?.hello()
    }
    fn snapshot(&mut self) -> Result<Snapshot, ClientError> {
        self.mock()?.snapshot()
    }
    fn events(&mut self, seq: i64) -> Result<Vec<UxEvent>, ClientError> {
        if self.wire.hold_events.load(SeqCst) {
            drop(self.mock()?);
            return Ok(Vec::new());
        }
        let events = self.mock()?.events(seq);
        self.wire.has.store(seq, SeqCst);
        self.wire.polls.fetch_add(1, SeqCst);
        events
    }
    fn try_act(
        &mut self,
        request: &ActionRequest,
    ) -> Result<Result<ActionResponse, ClientError>, ClientError> {
        self.wait(request);
        let unsent = self.wire.fate.compare_exchange(UNSENT, RUN, SeqCst, SeqCst);
        if unsent.is_ok() {
            return Err(ClientError::Offline("no greeting".into()));
        }
        Ok(self.act(request))
    }
    fn act(&mut self, request: &ActionRequest) -> Result<ActionResponse, ClientError> {
        self.wait(request);
        let silent = |why: &str| Err(ClientError::Offline(why.into()));
        match self.wire.fate.swap(RUN, SeqCst) {
            LATE => {
                self.mock()?.act(request)?;
                return silent("timed out");
            }
            DROP => return silent("timed out"),
            BUSY => return silent("engine busy"),
            // As the real client: `act` alone does not tell it from a lost answer.
            UNSENT => return silent("no greeting"),
            ACCEPT => {
                return Ok(ActionResponse {
                    request_id: request.request_id.clone(),
                    status: ActionStatus::Accepted,
                    receipt: None,
                    error: None,
                    challenge: None,
                    effects: Vec::new(),
                    result: None,
                });
            }
            _ => {}
        }
        let response = self.mock()?.act(request);
        if self.wire.lose_answer.swap(false, SeqCst) {
            self.wire.down.store(true, SeqCst);
            return Err(ClientError::Offline("test".into()));
        }
        response
    }
    fn query(&mut self, name: &str, args: &Value) -> Result<Value, ClientError> {
        let mut mock = self.mock()?;
        self.wire.lookups.lock().unwrap().push(name.into());
        if *self.wire.slow.lock().unwrap() == Some(name) {
            return Err(ClientError::Offline("timed out".into()));
        }
        let answers = self.wire.answers.lock().unwrap();
        answers
            .get(name)
            .map_or_else(|| mock.query(name, args), |answer| Ok(answer.clone()))
    }
}

pub struct Rig {
    pub screen: Operate,
    pub mock: Arc<Mutex<MockEngine>>,
    pub wire: Arc<Wire>,
    pub now: Instant,
    pub size: (u16, u16),
}

fn connect(mock: &Arc<Mutex<MockEngine>>, wire: &Arc<Wire>) -> Result<ForegroundWatch, LinkError> {
    let client = Client {
        mock: Arc::clone(mock),
        wire: Arc::clone(wire),
    };
    let mut link = EngineLink::new(client).with_access(|c| match c.wire.level.load(SeqCst) {
        OPERATE => LinkAccess::Operate { leased: false },
        STOP_ONLY => LinkAccess::StopOnly,
        _ => LinkAccess::ReadOnly,
    });
    link.connect()?;
    link.watch_foreground(|_| Ok(()))
}

pub fn scenario(name: &str) -> Value {
    let path = scenario_dir().join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

impl Rig {
    pub fn load(name: &str, seconds: f64) -> Self {
        Self::start(&scenario(name), seconds, OPERATE)
    }

    pub fn start(data: &Value, seconds: f64, level: u8) -> Self {
        let mut rig = Self::opening(data, seconds, level, false);
        rig.until("a connection", |r| r.screen.connected());
        rig.settle();
        rig
    }

    /// The home as the feed fills it.
    pub fn home(data: &Value) -> Self {
        Self::home_at(data, 0.0, OPERATE)
    }

    pub fn home_at(data: &Value, seconds: f64, level: u8) -> Self {
        let mut r = Self::start(data, seconds, level);
        // The terminal loop starts past the welcome too.
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(!r.screen.home_mut().key(enter));
        if r.screen.open_goal().is_some() {
            r.press(KeyCode::Esc);
        }
        // Without a goal it opens on the line of a new one.
        r.draw();
        if r.screen.cursor().is_some() {
            r.press(KeyCode::Esc);
        }
        r.refresh();
        r.settle();
        r
    }

    /// The feed's next reading of the engine.
    pub fn refresh(&mut self) {
        let state = self.mock.lock().unwrap().state().clone();
        self.screen.home_mut().refresh(Some(&state));
    }

    /// The screen as it opens. With `down` no engine answers until the wire is repaired.
    pub fn opening(data: &Value, seconds: f64, level: u8, down: bool) -> Self {
        let mut mock = MockEngine::from_json(&data.to_string()).unwrap();
        mock.advance(seconds).unwrap();
        let mock = Arc::new(Mutex::new(mock));
        let wire = Arc::new(Wire::default());
        wire.level.store(level, SeqCst);
        wire.down.store(down, SeqCst);
        let shared = (Arc::clone(&mock), Arc::clone(&wire));
        let now = Instant::now();
        let screen = Operate::new(move || connect(&shared.0, &shared.1), now);
        Self {
            screen,
            mock,
            wire,
            now,
            size: (100, 50),
        }
    }

    /// A connection of its own to the same engine.
    pub fn watch(&self) -> ForegroundWatch {
        connect(&self.mock, &self.wire).unwrap()
    }

    /// One turn of the terminal loop: take in the engine's news, then draw.
    pub fn draw(&mut self) -> String {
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

    /// The page of the first goal, which nothing opened by itself.
    pub fn draw_goal(&mut self) -> String {
        self.key('g');
        self.draw()
    }

    /// Let the shown page stay long enough for a key to act on it, with all that it looked up.
    pub fn settle(&mut self) {
        self.draw();
        self.until_still("the lookup", |r| {
            !r.screen.connected() || !r.screen.looking()
        });
        self.now += Duration::from_secs(1);
        self.draw();
    }

    pub fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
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

    /// The same without the person's clock moving on.
    pub fn until_still(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let end = Instant::now() + LIMIT;
        loop {
            let shown = self.draw();
            if done(self) {
                return;
            }
            assert!(Instant::now() < end, "no {what}:\n{shown}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Wait for the link without drawing: it reads the engine five times a second, and nothing on
    /// the screen changes before that.
    #[track_caller]
    fn until_link(&self, what: &str, done: impl Fn(&Wire) -> bool) {
        let end = Instant::now() + LIMIT;
        while !done(&self.wire) {
            assert!(Instant::now() < end, "no {what}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Take in all that the engine has sent so far. The person's clock stands still.
    #[track_caller]
    pub fn take_news(&mut self) {
        let last = self.mock.lock().unwrap().state().seq;
        // The link asks for what comes after an event only once the screen can have it.
        self.until_link("news", |wire| wire.has.load(SeqCst) >= last);
        self.draw();
    }

    /// The engine goes away, and the screen notices.
    #[track_caller]
    pub fn lose(&mut self) {
        let before = self.wire.refused.load(SeqCst);
        self.wire.down.store(true, SeqCst);
        self.until_link("loss", |wire| wire.refused.load(SeqCst) > before);
        self.until("the loss", |r| !r.screen.connected());
    }

    /// The engine is there again, and the screen has tried once more.
    #[track_caller]
    pub fn reconnect(&mut self) {
        self.wire.down.store(false, SeqCst);
        // The screen waits a second before it tries.
        self.now += Duration::from_secs(1);
        self.until("a connection", |r| r.screen.connected());
    }

    /// Wait until the engine's own question has left the screen. The link takes it back only
    /// after Esc, and until then another Esc would do the same again.
    pub fn question_gone(&mut self) {
        let end = Instant::now() + LIMIT;
        while self.draw().contains(ko(T::KeysDialog)) {
            assert!(Instant::now() < end, "the question stays:\n{}", self.draw());
            thread::sleep(Duration::from_millis(2));
        }
    }

    pub fn until_shown(&mut self, text: &str) {
        let end = Instant::now() + LIMIT;
        loop {
            let shown = self.draw();
            if shown.contains(text) {
                return;
            }
            assert!(Instant::now() < end, "no {text:?}:\n{shown}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    pub fn event(&mut self, key: KeyEvent) -> bool {
        self.screen.handle(Event::Key(key), self.now)
    }

    pub fn press(&mut self, code: KeyCode) {
        assert!(!self.event(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    pub fn key(&mut self, c: char) {
        self.press(KeyCode::Char(c));
    }

    pub fn enter(&mut self) {
        self.press(KeyCode::Enter);
    }

    pub fn idle(&mut self) {
        self.until("answer", |r| !r.screen.busy());
        self.settle();
    }

    pub fn sent(&self) -> Vec<ActionRequest> {
        self.mock.lock().unwrap().requests().to_vec()
    }

    /// Nothing reached the engine and nothing is on its way there.
    pub fn none_sent(&self) -> bool {
        !self.screen.busy() && self.sent().is_empty()
    }

    pub fn kinds(&self) -> Vec<ActionKind> {
        self.sent().iter().map(ActionRequest::action).collect()
    }

    pub fn phase(&self) -> GoalPhase {
        self.mock.lock().unwrap().state().goals[0].phase
    }

    pub fn advance(&mut self, seconds: f64) {
        self.mock.lock().unwrap().advance(seconds).unwrap();
    }
}

/// Run these cases, each with an engine of its own, and collect what went wrong in them. A case
/// spends most of its time waiting for its link to read the engine again, so some of them wait
/// side by side.
pub fn side_by_side<C: Send>(cases: Vec<C>, run: impl Fn(C) -> Vec<String> + Sync) -> Vec<String> {
    let cases = Mutex::new(cases.into_iter());
    let next = || cases.lock().unwrap().next();
    let work = || {
        let mut wrong = Vec::new();
        while let Some(case) = next() {
            wrong.extend(run(case));
        }
        wrong
    };
    thread::scope(|all| {
        let workers: Vec<_> = (0..8).map(|_| all.spawn(work)).collect();
        let done = workers.into_iter().map(|w| w.join());
        done.flat_map(|w| w.unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .collect()
    })
}

pub fn ko(text: T) -> &'static str {
    text.text(Locale::Ko)
}

/// The Korean text with its `{name}` places filled.
pub fn ko_with(text: T, values: &[(&str, &str)]) -> String {
    let empty = ko(text).to_owned();
    values.iter().fold(empty, |text, (name, value)| {
        text.replace(&format!("{{{name}}}"), value)
    })
}
