//! The path from a page module to the engine, with a stand-in module on a running goal. The
//! modules of screens 4 and 5 rely on it and test only their own rows and requests.
use super::*;
use orch_client::{ClientError, EngineClient};
use orch_contract::UxEvent;
use orch_mock::MockEngine;
use ratatui::{Terminal, backend::TestBackend, text::Line};
use serde_json::json;
use std::sync::Mutex;

const LIMIT: Duration = Duration::from_secs(20);

static STAND_IN: Module = Module {
    claims: |_| Some(T::WaitFailure),
    content: |v| json!([v.goal.cards_merged, v.json()]),
    rows: |_| 2,
    query: |_| Some(Look::Query("settings", json!({}))),
    stage: |_| T::Running,
    draw: |v, out| {
        let shown = format!("found={:?} open={:?}", v.json(), v.open);
        out.push(Line::from(shown));
        Some((0, 1))
    },
    keys: |_| T::KeysRead,
    key: |v, code| {
        let pause = |reason: &str| {
            Box::new(Request::about(
                &v.goal.goal_id,
                P::LaunchRevise {
                    text: reason.into(),
                },
            ))
        };
        match code {
            KeyCode::Enter => Step::Open(format!("item-{}", v.row)),
            KeyCode::Char('1') => Step::Send(pause("sent")),
            KeyCode::Char('2') => Step::Ask {
                title: T::AskCancel,
                detail: Some("what it undoes".into()),
                request: pause("asked"),
            },
            KeyCode::Char('3') => Step::Write {
                id: "note".into(),
                title: T::AskRevise,
                one_line: true,
            },
            KeyCode::Char('r') => Step::Reload,
            _ => Step::Tell(T::Unsupported),
        }
    },
    write: |v, id, text| {
        (id == "note").then(|| Request::about(&v.goal.goal_id, P::LaunchRevise { text }))
    },
};

/// The engine's side: what it was asked, and what it answers.
struct Engine {
    mock: MockEngine,
    down: bool,
    answer: Value,
    queries: usize,
    acts: Vec<ActionRequest>,
}

#[derive(Clone)]
struct Client(Arc<Mutex<Engine>>);

impl Client {
    fn with<R>(&self, f: impl FnOnce(&mut Engine) -> R) -> Result<R, ClientError> {
        let mut engine = self.0.lock().unwrap();
        if engine.down {
            return Err(ClientError::Offline("test".into()));
        }
        Ok(f(&mut engine))
    }
}

impl EngineClient for Client {
    fn hello(&mut self) -> Result<String, ClientError> {
        self.with(|e| e.mock.hello())?
    }
    fn snapshot(&mut self) -> Result<Snapshot, ClientError> {
        self.with(|e| e.mock.snapshot())?
    }
    fn events(&mut self, seq: i64) -> Result<Vec<UxEvent>, ClientError> {
        self.with(|e| e.mock.events(seq))?
    }
    fn act(&mut self, request: &ActionRequest) -> Result<ActionResponse, ClientError> {
        self.with(|e| {
            e.acts.push(request.clone());
            e.mock.act(request)
        })?
    }
    fn query(&mut self, name: &str, args: &Value) -> Result<Value, ClientError> {
        self.with(|e| {
            e.queries += 1;
            if name == "settings" {
                return Ok(e.answer.clone());
            }
            e.mock.query(name, args)
        })?
    }
}

struct Rig {
    screen: Operate,
    engine: Arc<Mutex<Engine>>,
    now: Instant,
}

impl Rig {
    fn new() -> Self {
        let mut rig = Self::start(MockEngine::load("home_running").unwrap(), |phase| {
            (phase == Phase::Running).then_some(&STAND_IN)
        });
        rig.until(|r| r.found() == Some(json!("first")));
        rig.settle();
        rig
    }

    fn start(mock: MockEngine, modules: fn(Phase) -> Option<&'static Module>) -> Self {
        let engine = Arc::new(Mutex::new(Engine {
            mock,
            down: false,
            answer: json!("first"),
            queries: 0,
            acts: Vec::new(),
        }));
        let (client, now) = (Client(Arc::clone(&engine)), Instant::now());
        let mut screen = Operate::new(
            move || {
                let mut link = crate::link::EngineLink::new(client.clone());
                link.connect()?;
                link.watch_foreground(|_| Ok(()))
            },
            now,
        );
        screen.modules = modules;
        Self {
            screen,
            engine,
            now,
        }
    }

    fn found(&self) -> Option<Value> {
        self.screen.page().and_then(|(_, v)| v.json().cloned())
    }

    fn draw(&mut self) -> String {
        self.screen.update(self.now);
        let mut terminal = Terminal::new(TestBackend::new(100, 40)).unwrap();
        let frame = terminal
            .draw(|f| f.render_widget(&self.screen, f.area()))
            .unwrap();
        frame.buffer.content().iter().map(|c| c.symbol()).collect()
    }

    /// Long enough on the screen, with the lookup that opening an item starts again.
    fn settle(&mut self) {
        self.until(|r| !r.screen.looking());
        self.now += Duration::from_secs(1);
        self.draw();
    }

    fn until(&mut self, done: impl Fn(&Self) -> bool) {
        let end = Instant::now() + LIMIT;
        loop {
            self.draw();
            if done(self) {
                return;
            }
            assert!(Instant::now() < end);
            self.now += Duration::from_millis(50);
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn press(&mut self, code: KeyCode) {
        let key = KeyEvent::new(code, KeyModifiers::NONE);
        assert!(!self.screen.handle(Event::Key(key), self.now));
    }

    fn answered(&mut self) {
        self.until(|r| !r.screen.busy());
        self.settle();
    }

    fn texts(&self) -> Vec<String> {
        let engine = self.engine.lock().unwrap();
        let text = |r: &ActionRequest| match &r.params {
            P::LaunchRevise { text } => text.clone(),
            other => panic!("{other:?}"),
        };
        engine.acts.iter().map(text).collect()
    }
}

#[test]
fn an_item_opens_from_its_row_and_esc_returns_to_it() {
    let mut r = Rig::new();
    r.press(KeyCode::Down);
    r.press(KeyCode::Enter);
    assert!(r.draw().contains("item-1"));
    r.press(KeyCode::Esc);
    assert!(r.draw().contains("open=None"));
    assert_eq!((r.screen.row, r.screen.goal_page), (1, true));
    r.press(KeyCode::Esc);
    assert!(!r.screen.goal_page);
    assert!(r.texts().is_empty());
}

#[test]
fn a_page_request_leaves_only_from_a_page_that_could_be_read() {
    let mut r = Rig::new();
    r.press(KeyCode::Enter);
    r.press(KeyCode::Char('1'));
    assert_eq!(r.screen.notice(), Some(T::Changed));
    r.settle();
    // The link refuses this action for a running goal, so it reaches no engine. The screen
    // says so, and that is the end of it.
    r.press(KeyCode::Char('1'));
    assert!(r.screen.busy());
    r.press(KeyCode::Char('1'));
    r.answered();
    assert_eq!(r.screen.notice(), Some(T::NotNow));
    assert!(r.texts().is_empty());
}

#[test]
fn a_question_shows_its_detail_and_takes_its_own_enter() {
    let mut r = Rig::new();
    r.press(KeyCode::Char('2'));
    assert!(r.draw().contains("what it undoes"));
    r.press(KeyCode::Enter);
    assert!(!r.screen.busy() && r.screen.dialog.is_some());
    r.settle();
    r.press(KeyCode::Enter);
    assert!(r.screen.busy() && r.screen.dialog.is_none());
}

#[test]
fn typed_text_goes_to_the_page_that_asked_for_it() {
    let mut r = Rig::new();
    r.press(KeyCode::Char('3'));
    r.press(KeyCode::Char('x'));
    r.settle();
    r.press(KeyCode::Enter);
    assert!(r.screen.busy());
    r.answered();

    r.screen.draft.replace(None);
    r.settle();
    r.press(KeyCode::Char('3'));
    r.press(KeyCode::Char('y'));
    // The answer it was written about is replaced.
    r.engine.lock().unwrap().answer = json!("second");
    r.screen.act_on_page(KeyCode::Char('r'), r.now);
    r.until(|r| r.found() == Some(json!("second")));
    assert!(r.screen.draft.borrow().is_none());
    assert_eq!(r.screen.notice(), Some(T::DraftDropped));
}

#[test]
fn a_query_runs_once_per_connection_and_blocks_keys_until_it_is_back() {
    let mut r = Rig::new();
    r.settle();
    assert_eq!(r.engine.lock().unwrap().queries, 1);
    r.press(KeyCode::Char('3'));
    r.press(KeyCode::Char('x'));
    r.engine.lock().unwrap().down = true;
    r.until(|r| !r.screen.connected());
    assert!(r.screen.looking());
    r.engine.lock().unwrap().down = false;
    r.until(|r| r.screen.connected() && !r.screen.looking());
    assert_eq!(r.engine.lock().unwrap().queries, 2);
    // The same answer: the text is still about what the page shows.
    assert!(r.screen.draft.borrow().is_some());

    r.screen.fetch.as_mut().unwrap().again = true;
    r.settle();
    r.screen.fetch.as_mut().unwrap().again = true;
    r.press(KeyCode::Enter);
    assert_eq!(r.screen.notice(), Some(T::Loading));
}

static HOLD: Module = Module {
    query: |v| {
        let mut rows = v.snapshot.todo.decide_now.iter();
        let row = rows.find(|i| i.kind == orch_contract::TodoKind::Unhold)?;
        Some(Look::Diagnosis(Box::new(row.clone())))
    },
    content: |v| json!([v.diagnosis().map(|d| d.report())]),
    key: |v, code| {
        let Some(d) = v.diagnosis().filter(|_| code == KeyCode::Char('1')) else {
            return Step::Nothing;
        };
        let params = P::HoldRetryHint {
            card_id: d.report().card_id.clone(),
            hint: "check the input".into(),
        };
        Step::Send(Box::new(Request {
            diagnosed: true,
            ..Request::about(&v.goal.goal_id, params)
        }))
    },
    ..STAND_IN_BASE
};

const STAND_IN_BASE: Module = Module {
    claims: |_| Some(T::WaitFailure),
    content: |_| Value::Null,
    rows: |_| 0,
    query: |_| None,
    stage: |_| T::Running,
    draw: |_, _| None,
    keys: |_| T::KeysRead,
    key: |_, _| Step::Nothing,
    write: |_, _, _| None,
};

#[test]
fn a_choice_of_a_diagnosis_reaches_the_engine_once_and_asks_there() {
    let mut mock = MockEngine::load("hold_three_strikes").unwrap();
    mock.play_to_end().unwrap();
    let mut r = Rig::start(mock, |phase| (phase == Phase::Running).then_some(&HOLD));
    r.until(|r| {
        let page = r.screen.page();
        page.is_some_and(|(_, v)| v.diagnosis().is_some())
    });
    r.settle();
    r.press(KeyCode::Char('1'));
    r.press(KeyCode::Char('1'));
    r.answered();
    assert!(r.screen.asking());
    r.press(KeyCode::Enter);
    r.answered();
    let engine = r.engine.lock().unwrap();
    let sent: Vec<_> = engine.acts.iter().map(ActionRequest::action).collect();
    assert_eq!(sent, [ActionKind::HoldRetryHint, ActionKind::Confirm]);
}
