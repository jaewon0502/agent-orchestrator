//! The path from a page module to the engine, with a stand-in module on a running goal. The
//! modules of screens 4 and 5 rely on it and test only their own rows and requests.
use super::*;
use crate::link::{EngineLink, LinkAccess};
use orch_client::{ClientError, EngineClient};
use orch_contract::UxEvent;
use orch_mock::MockEngine;
use ratatui::{
    Terminal, backend::TestBackend, buffer::Buffer, layout::Rect, text::Line, widgets::Widget,
};
use serde_json::json;
use std::sync::Mutex;

const LIMIT: Duration = Duration::from_secs(20);

static STAND_IN: Module = Module {
    claims: |_| Some(T::WaitFailure),
    answers: |_, _| false,
    content: |v| json!([v.goal.cards_merged, v.json()]),
    rows: |_| 2,
    row_name: |_, _| None,
    query: |_| Some(Look::Query("doctor", json!({}))),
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
                pinned: true,
                optional: false,
            },
            KeyCode::Char('4') => Step::Write {
                id: "note".into(),
                title: T::AskFeedback,
                one_line: true,
                pinned: false,
                optional: false,
            },
            KeyCode::Char('5') => Step::Copy("npm run\u{1b}[31m dev".into()),
            KeyCode::Char('r') => Step::Reload,
            _ => Step::Tell(T::Unsupported),
        }
    },
    write: |v, id, text| match id {
        "note" => Ok(Request::about(&v.goal.goal_id, P::LaunchRevise { text })),
        _ => Err(T::NotNow),
    },
};

/// The engine's side: what it was asked, and what it answers.
struct Engine {
    mock: MockEngine,
    down: bool,
    /// The next poll finds a heartbeat and nothing else.
    beat: bool,
    answer: Value,
    queries: usize,
    acts: Vec<ActionRequest>,
}

#[derive(Clone)]
struct Client(Arc<Mutex<Engine>>, LinkAccess);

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
        self.with(|e| {
            if !std::mem::take(&mut e.beat) {
                return e.mock.events(seq);
            }
            let s = e.mock.state();
            Ok(vec![UxEvent {
                run_id: s.run_id.clone(),
                seq: seq + 1,
                at: s.at + 1.0,
                body: orch_contract::UxEventBody::Heartbeat {},
            }])
        })?
    }
    fn act(&mut self, request: &ActionRequest) -> Result<ActionResponse, ClientError> {
        self.with(|e| {
            e.acts.push(request.clone());
            e.mock.act(request)
        })?
    }
    fn query(&mut self, name: &str, args: &Value) -> Result<Value, ClientError> {
        self.with(|e| {
            if name == "doctor" {
                e.queries += 1;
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
        Self::allowed(mock, modules, LinkAccess::Operate { leased: false })
    }

    fn allowed(
        mock: MockEngine,
        modules: fn(Phase) -> Option<&'static Module>,
        access: LinkAccess,
    ) -> Self {
        let engine = Arc::new(Mutex::new(Engine {
            mock,
            down: false,
            beat: false,
            answer: json!("first"),
            queries: 0,
            acts: Vec::new(),
        }));
        let (client, now) = (Client(Arc::clone(&engine), access), Instant::now());
        let mut screen = Operate::new(
            move || {
                let mut link = EngineLink::new(client.clone()).with_access(|c| c.1);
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
    // An item of that item, and back one step at a time.
    r.settle();
    r.press(KeyCode::Enter);
    assert!(r.draw().contains("item-0"));
    r.press(KeyCode::Esc);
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

#[test]
fn a_stage_that_starts_again_after_a_failure_counts_from_there() {
    let mut mock = MockEngine::load("s3_plan_failed").unwrap();
    mock.advance(40.0).unwrap();
    let failed = mock.state().clone();
    assert!(failed.phase0[0].failure.is_some());
    let mut history = design::History::default();
    history.follow(&failed);
    let mut again = failed.clone();
    again.at += 300.0;
    history.follow(&again);
    assert_ne!(history.since(&again.phase0[0].goal_id), Some(again.at));
    again.phase0[0].failure = None;
    history.follow(&again);
    assert_eq!(history.since(&again.phase0[0].goal_id), Some(again.at));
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
    answers: |_, _| false,
    content: |_| Value::Null,
    rows: |_| 0,
    row_name: |_, _| None,
    query: |_| None,
    stage: |_| T::Running,
    draw: |_, _| None,
    keys: |_| T::KeysRead,
    key: |_, _| Step::Nothing,
    write: |_, _, _| Err(T::NotNow),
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

#[test]
fn text_about_the_goal_alone_outlives_a_change_of_the_page() {
    let mut r = Rig::new();
    r.press(KeyCode::Char('4'));
    r.press(KeyCode::Char('y'));
    r.engine.lock().unwrap().answer = json!("second");
    r.screen.act_on_page(KeyCode::Char('r'), r.now);
    r.until(|r| r.found() == Some(json!("second")));
    assert!(r.screen.draft.borrow().is_some());
    assert_ne!(r.screen.notice(), Some(T::DraftDropped));
}

#[test]
fn a_copy_sends_nothing_and_shows_the_text_when_it_fails() {
    let mut r = Rig::new();
    for (route, notice) in [
        (CopyRoute::Pbcopy, T::Copied),
        (CopyRoute::Manual, T::CopyByHand),
    ] {
        let copied = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&copied);
        r.screen.set_copier(move |text| {
            seen.lock().unwrap().push(text.to_owned());
            route
        });
        r.press(KeyCode::Char('5'));
        assert_eq!(copied.lock().unwrap().len(), 1);
        assert_eq!(r.screen.notice(), Some(notice));
        assert!(r.draw().contains("npm run dev"));
    }
    assert!(!r.screen.busy() && r.texts().is_empty());
}

static GALLERY: Module = Module {
    query: |v| {
        Some(Look::Query(
            "proof",
            json!({"target": {"kind": "goal", "id": v.goal.goal_id}}),
        ))
    },
    key: |v, _| {
        let bundle = v
            .json()
            .and_then(|b| serde_json::from_value(b.clone()).ok());
        Step::Picture(bundle.unwrap(), "pa-31".into())
    },
    ..STAND_IN_BASE
};

#[test]
fn a_picture_opens_once_and_only_at_the_path_the_engine_confirmed() {
    for (dir, shows, notice) in [
        (Some("/work/orch-state"), true, T::PictureOpened),
        (Some("/work/orch-state"), false, T::PicturePath),
        // The engine keeps its files elsewhere: its path is not the expected one.
        (Some("/work/other"), true, T::LoadFailed),
        (None, true, T::NotNow),
    ] {
        let mock = MockEngine::load("s5_proof_web").unwrap();
        let mut r = Rig::start(mock, |phase| (phase == Phase::Running).then_some(&GALLERY));
        if let Some(dir) = dir {
            r.screen.set_state_dir(dir.into());
        }
        let opened = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&opened);
        r.screen.set_viewer(move |path| {
            seen.lock().unwrap().push(path.to_owned());
            shows
        });
        r.until(|r| r.screen.page().is_some_and(|(_, v)| v.json().is_some()));
        r.settle();
        r.press(KeyCode::Char('o'));
        r.press(KeyCode::Char('o'));
        r.answered();
        assert_eq!(r.screen.notice(), Some(notice), "{dir:?} {shows}");
        let asked = r.engine.lock().unwrap().acts.len();
        assert_eq!(asked, usize::from(dir.is_some()));
        let confirmed = dir == Some("/work/orch-state");
        assert_eq!(opened.lock().unwrap().len(), usize::from(confirmed));
        if notice == T::PicturePath {
            assert!(r.draw().contains("/work/orch-state/proofs/G3/"));
        }
    }
}

#[test]
fn a_question_is_offered_before_results_to_read() {
    let page = |id: &str, why| (id.to_owned(), why);
    let all = [
        page("G1", None),
        page("G2", Some(T::WaitFinish)),
        page("G3", Some(T::WaitQuestions)),
    ];
    let first = |n: usize| first_page(&all[..n]).map(|(id, _)| id.as_str());
    assert_eq!(first(3), Some("G3"));
    assert_eq!(first(2), Some("G2"));
    assert_eq!(first(1), Some("G1"));
    assert_eq!(first(0), None);
}

#[test]
fn a_receipt_ends_the_wait_for_its_request() {
    let receipt = json!({"receipt_id": "F12",
        "message": {"key": "receipt.received", "args": {}, "text_args": {}}});
    for (receipt, waits) in [(Value::Null, true), (receipt, false)] {
        let mut r = Rig::new();
        let (done, reply) = mpsc::channel();
        r.screen.sent = Some(Sent {
            reply,
            goal: r.screen.goal.clone().unwrap(),
            about: None,
            open: None,
            question: None,
            from_draft: false,
            settles: false,
            basis: Basis::Goals(Vec::new()),
            before: r.screen.current(),
        });
        let response = json!({"request_id": "x", "status": "accepted", "receipt": receipt});
        done.send(Ok(serde_json::from_value(response).unwrap()))
            .unwrap();
        r.draw();
        assert_eq!(r.screen.busy(), waits);
    }
}

static UNHOLDS: Module = Module {
    answers: |_, item| item.kind == orch_contract::TodoKind::Unhold,
    ..STAND_IN_BASE
};

#[test]
fn the_home_counts_only_the_rows_a_page_can_answer() {
    let mock = MockEngine::load("home_running").unwrap();
    let snapshot = mock.state().clone();
    let rows = &snapshot.todo.decide_now;
    let holds = rows
        .iter()
        .filter(|i| i.kind == orch_contract::TodoKind::Unhold)
        .count();
    assert!(0 < holds && holds < rows.len());
    let mut r = Rig::start(mock, |phase| (phase == Phase::Running).then_some(&UNHOLDS));
    r.until(|r| r.screen.connected());
    r.screen.home.refresh(Some(&snapshot));
    r.press(KeyCode::Esc);
    assert_eq!(r.screen.choices().len(), holds);
    let shown = r.draw().replace(' ', "");
    let others = rows.len() - holds;
    let head = format!("결정{holds}건·볼수만있음{others}건");
    assert!(shown.contains(&head), "{shown}");
    // The page of each row says the same. Enter itself opens the goal of these rows.
    let _ = r.screen.home.key(KeyEvent::from(KeyCode::Enter));
    let mut named = 0;
    for _ in rows {
        named += usize::from(!r.draw().replace(' ', "").contains("◆볼수만있음"));
        r.press(KeyCode::Right);
    }
    assert_eq!(named, holds);

    // Nothing can be answered while the engine is away.
    r.engine.lock().unwrap().down = true;
    r.until(|r| !r.screen.connected());
    assert!(r.screen.choices().is_empty());
}

#[test]
fn a_failed_preparation_is_a_decision_of_its_own_page() {
    let mut mock = MockEngine::load("s2_local_fail").unwrap();
    let waiting = |s: &Snapshot| {
        let kind = orch_contract::TodoKind::PrepFailed;
        let mut rows = s.todo.decide_now.iter().filter(|i| i.kind == kind);
        rows.next().map(|i| i.item_id.clone())
    };
    for _ in 0..600 {
        if waiting(mock.state()).is_some() {
            break;
        }
        mock.advance(1.0).unwrap();
    }
    let row = waiting(mock.state());
    let mut r = Rig::start(mock, |_| None);
    r.until(|r| r.screen.connected());
    assert_eq!(r.screen.choices().into_iter().next(), row);
    assert!(row.is_some());
}

/// The to-do list offers the choices of a failure too. A request without the row it answers is
/// refused, so each number would do nothing.
#[test]
fn a_choice_of_a_failure_names_the_row_that_offers_it() {
    use orch_contract::TodoKind::{PlanFailed, PrepFailed};
    let cases = [
        ("s2_local_fail", PrepFailed),
        ("s3_plan_failed", PlanFailed),
    ];
    for (name, kind) in cases {
        let failed = |s: &Snapshot| {
            let mut rows = s.todo.decide_now.iter();
            let row = rows.find(|i| i.kind == kind);
            row.map(|i| (i.item_id.clone(), i.version))
        };
        for back in [false, true] {
            let mut mock = MockEngine::load(name).unwrap();
            for _ in 0..600 {
                if failed(mock.state()).is_some() {
                    break;
                }
                mock.advance(1.0).unwrap();
            }
            let (item, version) = failed(mock.state()).unwrap();
            let mut r = Rig::start(mock, |_| None);
            r.until(|r| r.screen.connected());
            r.settle();
            r.press(KeyCode::Char(if back { '2' } else { '1' }));
            if kind == PlanFailed && !back {
                // The first choice takes a text.
                "x".chars().for_each(|c| r.press(KeyCode::Char(c)));
                r.press(KeyCode::Enter);
            }
            r.answered();
            let engine = r.engine.lock().unwrap();
            let sent: Vec<_> = engine
                .acts
                .iter()
                .map(|a| (a.item_id.clone(), a.expect.item_version))
                .collect();
            assert_eq!(sent, [(Some(item), Some(version))], "{name} {back}");
        }
    }
}

#[test]
fn a_page_asks_for_a_decision_only_where_one_can_be_sent() {
    let l = Locale::Ko;
    for (access, asks) in [
        (LinkAccess::Operate { leased: false }, true),
        (LinkAccess::StopOnly, false),
        (LinkAccess::ReadOnly, false),
    ] {
        let mock = MockEngine::load("home_running").unwrap();
        let modules = |phase| (phase == Phase::Running).then_some(&STAND_IN);
        let mut r = Rig::allowed(mock, modules, access);
        r.until(|r| r.screen.connected());
        // The goal opened at the start, and the goals `g` and Tab reach, are the same.
        assert_eq!(r.screen.open_goal(), Some("G3"));
        assert_eq!(r.screen.pages(), [("G3".into(), Some(T::WaitFailure))]);
        r.press(KeyCode::Esc);
        let home = r.draw().replace(' ', "");
        let says = |why: T| home.contains(&format!("·G3{}", why.text(l).replace(' ', "")));
        assert_eq!(says(T::WaitFailure), asks, "{home}");
        assert_eq!(says(T::Running), !asks, "{home}");
        r.press(KeyCode::Char('g'));
        assert_eq!(r.screen.open_goal(), Some("G3"));
    }
}

impl Rig {
    /// Let the link publish a frame that the screen has not taken in, as between its check of a
    /// key and the request. `Rig::draw` would take it in.
    fn outrun(&self, change: impl FnOnce(&mut Engine)) {
        change(&mut self.engine.lock().unwrap());
        let shown = Arc::clone(&self.screen.frame.as_ref().unwrap().snapshot);
        let Link::Live(watch) = &self.screen.link else {
            panic!("no connection");
        };
        let end = Instant::now() + LIMIT;
        while Arc::ptr_eq(&watch.latest().unwrap(), &shown) {
            assert!(Instant::now() < end, "no newer frame");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn acts(&self) -> usize {
        self.engine.lock().unwrap().acts.len()
    }
}

fn questions() -> Rig {
    let mut mock = MockEngine::load("s0_three_questions").unwrap();
    mock.advance(5.0).unwrap();
    let mut r = Rig::start(mock, |_| None);
    r.until(|r| r.screen.connected());
    r.settle();
    r
}

/// The terminal loop drops a key from a window that changed since the last drawing. `!` must
/// stop everything there too, once, and nothing else may act on what the person did not see.
#[test]
fn only_the_full_stop_counts_in_a_window_that_just_changed() {
    use KeyCode::{Char, Enter, Esc};
    let key = |code, with| KeyEvent::new(code, with);
    let (none, shift) = (KeyModifiers::NONE, KeyModifiers::SHIFT);
    let size = ratatui::layout::Size::new(40, 10);
    for stop in [key(Char('!'), none), key(Char('!'), shift)] {
        for writing in [false, true] {
            let mut r = questions();
            if writing {
                r.press(Char('4'));
                r.press(Char('a'));
                r.draw();
            }
            assert!(r.screen.counts_unseen(stop, size, r.now));
            assert!(!r.screen.handle(Event::Key(stop), r.now));
            // The terminal tells of the new size later, and that is no second stop.
            let resize = Event::Resize(size.width, size.height);
            assert!(!r.screen.handle(resize, r.now));
            r.until(|r| r.acts() > 0);
            r.settle();
            let engine = r.engine.lock().unwrap();
            let acts: Vec<_> = engine.acts.iter().map(ActionRequest::action).collect();
            assert_eq!(acts, [ActionKind::Stop]);
        }
    }
    let held = |kind| {
        let mut key = key(Char('!'), none);
        key.kind = kind;
        key
    };
    let mut r = questions();
    for other in [
        key(Char('!'), KeyModifiers::ALT),
        key(Char('!'), KeyModifiers::CONTROL),
        held(KeyEventKind::Repeat),
        held(KeyEventKind::Release),
        key(Enter, none),
        key(Esc, none),
        key(Char('1'), none),
        key(Char('q'), none),
    ] {
        assert!(!r.screen.counts_unseen(other, size, r.now), "{other:?}");
    }
    assert_eq!(r.acts(), 0);
}

fn first_answer(r: &Rig) -> Request {
    let session = r.screen.session().unwrap();
    let params = P::Phase0Answer {
        question_id: session.questions[0].question_id.clone(),
        choice: AnswerChoice::Opt1,
        free_text: None,
    };
    Request::about(&session.goal_id, params)
}

#[test]
fn a_heartbeat_between_the_check_and_the_request_does_not_refuse_it() {
    let mut r = questions();
    assert!(r.screen.ready(r.now));
    let request = first_answer(&r);
    let page = r.screen.current();
    r.outrun(|engine| engine.beat = true);
    r.screen.submit_request(request, false, r.now);
    assert_eq!(r.screen.notice(), None);
    assert!(r.screen.current() == page);
    r.answered();
    assert_eq!(r.acts(), 1);
}

#[test]
fn a_change_of_the_page_between_the_check_and_the_request_still_refuses_it() {
    let mut r = questions();
    assert!(r.screen.ready(r.now));
    let request = first_answer(&r);
    let other = ActionRequest::new(
        "other",
        request.params.clone(),
        None,
        request.target.clone(),
        request.expect.clone(),
    );
    // Another terminal answers the question first.
    r.outrun(|engine| {
        engine.mock.act(&other).unwrap();
        engine.mock.advance(1.0).unwrap();
    });
    r.screen.submit_request(request, false, r.now);
    assert_eq!(r.screen.notice(), Some(T::Changed));
    assert!(!r.screen.busy());
    assert_eq!(r.acts(), 0);
}

/// The link publishes a loss first and then answers the request that met it.
#[test]
fn an_answer_behind_the_loss_is_taken_in_the_same_turn() {
    for stops in [false, true] {
        let mut r = questions();
        let (done, reply) = mpsc::channel();
        if stops {
            r.screen.stop = Some(reply);
        } else {
            let goal = r.screen.goal.clone().unwrap();
            r.screen.sent = Some(Sent {
                reply,
                basis: r.screen.basis(Some(&goal)),
                goal,
                about: None,
                open: None,
                question: None,
                from_draft: false,
                settles: false,
                before: r.screen.current(),
            });
        }
        r.screen.link = Link::Live(ForegroundWatch::lost_before(move || {
            done.send(Err(LinkError::NoAnswer)).unwrap();
        }));
        r.screen.update(r.now);
        assert!(!r.screen.connected());
        let told = if stops { T::StopUnknown } else { T::Unknown };
        assert_eq!(r.screen.notice(), Some(told));
        assert!(r.screen.sent.is_none() && r.screen.stop.is_none());
    }
}

/// A path or a new goal in an answer belongs to the item that asked for it.
#[test]
fn a_result_is_kept_only_for_the_item_that_asked() {
    for (goal, open, kept) in [
        ("G3", Some("item-1"), true),
        ("G3", Some("item-0"), false),
        ("G3", None, false),
        ("G9", Some("item-1"), false),
    ] {
        let mut r = Rig::new();
        assert_eq!(r.screen.goal.as_deref(), Some("G3"));
        r.screen.open.push(("item-1".into(), 0, None));
        let (done, reply) = mpsc::channel();
        r.screen.sent = Some(Sent {
            reply,
            goal: goal.into(),
            about: None,
            open: open.map(str::to_owned),
            question: None,
            from_draft: false,
            settles: false,
            basis: Basis::Goals(Vec::new()),
            before: None,
        });
        let response = json!({"request_id": "x", "status": "done",
            "result": {"kind": "workspace_path", "path": "/work/C1"}});
        done.send(Ok(serde_json::from_value(response).unwrap()))
            .unwrap();
        r.draw();
        assert!(r.screen.sent.is_none());
        assert_eq!(r.screen.result.is_some(), kept, "{goal} {open:?}");
    }
}

/// Every way in which a request can end without an answer keeps the goal it is about.
#[test]
fn a_request_that_failed_names_its_goal_unless_its_page_is_open() {
    use LinkError::{
        Expired, InvalidAction, NoAnswer, NoConfirmation, Offline, ReadOnly, StaleSkills,
    };
    for (error, told) in [
        (Expired, T::Expired),
        (NoConfirmation, T::Changed),
        (InvalidAction, T::NotNow),
        (StaleSkills, T::Stale),
        (ReadOnly, T::NoRights),
        (NoAnswer, T::NoAnswer),
        (Offline, T::Unknown),
    ] {
        for (about, name) in [(Some("G9"), "목표 G9 · "), (Some("G3"), ""), (None, "")] {
            let mut r = Rig::new();
            let (done, reply) = mpsc::channel();
            r.screen.sent = Some(Sent {
                reply,
                goal: about.unwrap_or_default().into(),
                about: about.map(str::to_owned),
                open: None,
                question: None,
                from_draft: false,
                settles: false,
                basis: r.screen.basis(None),
                before: None,
            });
            done.send(Err(error)).unwrap();
            r.draw();
            let (text, _) = r.screen.status(Locale::Ko).unwrap();
            assert_eq!(
                text,
                format!("{name}{}", told.text(Locale::Ko)),
                "{about:?}"
            );
        }
    }
}

/// The name of the goal costs the reason of a refusal nothing, also in a narrow window.
#[test]
fn a_long_reason_is_shown_to_its_end_after_a_goals_name() {
    for (about, home) in [("G3", false), ("G9", false), ("G3", true)] {
        let mut r = Rig::new();
        r.screen.goal_page = !home;
        r.screen.notice = Some(Notice {
            text: T::Rejected,
            detail: Some("x ".repeat(59) + "END"),
            about: Some(about.into()),
        });
        let area = Rect::new(0, 0, 48, 20);
        let mut buffer = Buffer::empty(area);
        (&r.screen).render(area, &mut buffer);
        let shown: String = buffer.content.iter().map(|c| c.symbol()).collect();
        assert!(shown.contains("END"), "{about} {home}: {shown}");
    }
}

/// How the screen ends once its terminal is gone, in a process of its own.
#[cfg(unix)]
mod lost_terminal {
    use super::*;
    use crate::maedeup::terminal::tests::{
        DONE, FAILED, HIDE, READY, at_a_terminal, end, gone, read_to, signal,
    };
    use std::{env, fs, path::PathBuf, process::exit};

    const CHILD: &str = "ORCH_TEST_OPERATE";
    const CLOSED: &str = "ORCH_TEST_CLOSED";

    /// Leaves a file once the connection is closed in order.
    struct Watched(Client, PathBuf);

    impl Drop for Watched {
        fn drop(&mut self) {
            fs::write(&self.1, "").unwrap();
        }
    }

    impl EngineClient for Watched {
        fn hello(&mut self) -> Result<String, ClientError> {
            self.0.hello()
        }
        fn snapshot(&mut self) -> Result<Snapshot, ClientError> {
            self.0.snapshot()
        }
        fn events(&mut self, seq: i64) -> Result<Vec<UxEvent>, ClientError> {
            self.0.events(seq)
        }
        fn act(&mut self, request: &ActionRequest) -> Result<ActionResponse, ClientError> {
            self.0.act(request)
        }
        fn query(&mut self, name: &str, args: &Value) -> Result<Value, ClientError> {
            self.0.query(name, args)
        }
    }

    #[test]
    fn child_with_the_screen() {
        let Ok(what) = env::var(CHILD) else {
            return;
        };
        let closed = PathBuf::from(env::var_os(CLOSED).unwrap());
        let rig = Rig::start(MockEngine::load("home_running").unwrap(), page::module);
        let engine = Arc::clone(&rig.engine);
        let connect = move || {
            let client = Client(Arc::clone(&engine), LinkAccess::Operate { leased: false });
            let client = Watched(client, closed.clone());
            let mut link = EngineLink::new(client).with_access(|c| c.0.1);
            link.connect()?;
            link.watch_foreground(|_| Ok(()))
        };
        let mut drawn = false;
        let ended = run_in(None, connect, Options::default(), None, |screen| {
            // The first turn has no frame yet, and only a connected screen has one to close.
            if !std::mem::replace(&mut drawn, screen.frame.is_some()) || what == "view" {
                return;
            }
            let mut prefs = screen.home.preferences();
            prefs.animate = !prefs.animate;
            screen.home.set_preferences(prefs);
            gone();
            match what.as_str() {
                "draw" => {}
                "close" => screen.left = Some(ExitChoice::Background),
                "panic" => panic!("simulated panic"),
                _ => unreachable!("{what}"),
            }
        });
        exit(match ended {
            Ok(Some(ExitChoice::Background)) => DONE,
            Ok(_) => 1,
            Err(_) => FAILED,
        });
    }

    fn start(what: &str) -> (std::process::Child, fs::File, tempfile::TempDir) {
        let home = tempfile::tempdir().unwrap();
        let closed = home.path().join("closed");
        let vars = [
            (CHILD, what),
            (CLOSED, closed.to_str().unwrap()),
            ("HOME", home.path().to_str().unwrap()),
        ];
        let test = "maedeup::operate::tests::lost_terminal::child_with_the_screen";
        let (child, terminal) = at_a_terminal(test, &vars, HIDE);
        (child, terminal, home)
    }

    /// The connection sends an accepted stop before it closes, and the display settings are kept.
    #[test]
    fn a_lost_terminal_costs_the_screen_nothing_that_it_does_at_its_end() {
        // What ended it, its exit code, and whether it closed the connection and saved.
        let ends = [
            ("draw", FAILED, true, false),
            ("close", DONE, true, true),
            // A test program ends with 101 after a panic, as `main` does.
            ("panic", 101, true, false),
        ];
        let ended = ends.map(|(what, ..)| {
            let (child, mut terminal, home) = start(what);
            read_to(&mut terminal, READY);
            drop(terminal);
            let ended = end(child).expect(what);
            let has = |name: &str| home.path().join(name).exists();
            let saved = has(".config/agent-orchestrator/maedeup.json");
            (what, ended.code(), has("closed"), saved)
        });
        let want = ends.map(|(what, code, closed, saved)| (what, Some(code), closed, saved));
        assert_eq!(ended, want);
    }

    #[test]
    fn a_closed_terminal_ends_the_screen_by_its_signal() {
        let (child, mut terminal, _home) = start("view");
        // The first frame was up, and the screen asks for input before the next.
        read_to(&mut terminal, HIDE);
        drop(terminal);
        signal(&child, "HUP");
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(end(child).expect("still open").signal(), Some(1));
    }
}
