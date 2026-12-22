//! The operating screen against the Mock engine: what the person sees, which keys send a
//! request, and that nothing else does (DESIGN.md §25.1, §25.2, §26.11).
//!
//! The screen's clock is virtual, so the guards against repeated keys need no real delay. The
//! subscription runs on its own thread; `Rig::until` waits for its result, never for a time.
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use orch_client::{ClientError, EngineClient};
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionResponse, AnswerChoice, CONTRACT_VERSION,
    GoalPhase, Locale, Snapshot, UxEvent,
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
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering::SeqCst},
    },
    thread,
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(20);
const OPERATE: u8 = 0;
const STOP_ONLY: u8 = 1;
const READ_ONLY: u8 = 2;

#[derive(Default)]
struct Wire {
    /// Every call fails, as after the engine went away.
    down: AtomicBool,
    /// The next action reaches the engine but its answer is lost with the connection.
    lose_answer: AtomicBool,
    level: AtomicU8,
    polls: AtomicUsize,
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
        let events = self.mock()?.events(seq);
        self.wire.polls.fetch_add(1, SeqCst);
        events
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
    fn load(name: &str, seconds: f64) -> Self {
        Self::start(&scenario(name), seconds, OPERATE)
    }

    fn start(data: &Value, seconds: f64, level: u8) -> Self {
        let mut mock = MockEngine::from_json(&data.to_string()).unwrap();
        mock.advance(seconds).unwrap();
        let mock = Arc::new(Mutex::new(mock));
        let wire = Arc::new(Wire::default());
        wire.level.store(level, SeqCst);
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

    /// The same without the person's clock moving on.
    fn until_shown(&mut self, text: &str) {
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

    fn idle(&mut self) {
        self.until("answer", |r| !r.screen.busy());
        self.settle();
    }

    fn sent(&self) -> Vec<ActionRequest> {
        self.mock.lock().unwrap().requests().to_vec()
    }

    fn kinds(&self) -> Vec<ActionKind> {
        self.sent().iter().map(ActionRequest::action).collect()
    }

    fn phase(&self) -> GoalPhase {
        self.mock.lock().unwrap().state().goals[0].phase
    }

    fn advance(&mut self, seconds: f64) {
        self.mock.lock().unwrap().advance(seconds).unwrap();
    }
}

fn ko(text: T) -> &'static str {
    text.text(Locale::Ko)
}

#[test]
fn a_person_answers_each_question_and_asks_for_the_blueprint() {
    let mut r = Rig::load("s0_three_questions", 5.0);
    assert_eq!(r.screen.open_goal(), Some("G1"));
    let shown = r.draw();
    assert!(shown.contains(ko(T::StopKey)) && shown.contains(ko(T::Recommended)));

    r.key('1');
    r.idle();
    // The next question without an answer is selected: `4` opens its input line.
    r.key('4');
    assert!(r.screen.busy() || r.draw().contains(ko(T::AskAnswer)));
    for c in "우리 팀만".chars() {
        r.key(c);
    }
    assert!(r.draw().contains("우리 팀만") && r.screen.cursor().is_some());
    r.enter();
    r.idle();
    // The Hangul letter on the same key works as well.
    r.key('ㄴ');
    r.idle();
    r.enter();
    r.idle();

    let sent = r.sent();
    let answers: Vec<_> = sent
        .iter()
        .filter_map(|q| match &q.params {
            ActionParams::Phase0Answer {
                question_id,
                choice,
                free_text,
            } => Some((question_id.as_str(), *choice, free_text.as_deref())),
            _ => None,
        })
        .collect();
    assert_eq!(
        answers,
        [
            ("q1", AnswerChoice::Opt1, None),
            ("q2", AnswerChoice::Free, Some("우리 팀만")),
            ("q3", AnswerChoice::AiDecide, None),
        ]
    );
    assert_eq!(sent.len(), 4);
    assert_eq!(sent[3].action(), ActionKind::Phase0QuestionsDone);
    assert!(
        sent.iter()
            .all(|q| q.target.as_ref().is_some_and(|t| t.id.as_str() == "G1"))
    );
    let mut ids: Vec<_> = sent.iter().map(|q| q.request_id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 4);
    assert_eq!(r.phase(), GoalPhase::Blueprint);
    assert!(r.mock.lock().unwrap().unused_responses().is_empty());
}

#[test]
fn approval_names_the_drawn_version_and_a_held_enter_sends_it_once() {
    let mut r = Rig::load("s1_web", 7.0);
    let shown = r.draw();
    assert!(
        shown.contains("v1") && shown.contains(ko(T::KeysBlueprint).split(" · ").next().unwrap())
    );
    for _ in 0..20 {
        r.enter();
        r.now += Duration::from_millis(40);
        r.draw();
    }
    assert!(!r.event(KeyEvent::new_with_kind(
        KeyCode::Enter,
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    )));
    r.idle();
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].action(), ActionKind::BlueprintConfirm);
    let displayed = sent[0].expect.blueprint.as_ref().unwrap();
    assert_eq!(
        (displayed.version, displayed.hash.as_str()),
        (1, "sha256:g1-v1")
    );
    assert_eq!(r.screen.notice(), Some(T::Done));
    assert_ne!(r.phase(), GoalPhase::Blueprint);
    // The page moved on: another Enter has nothing to approve.
    r.enter();
    r.settle();
    assert_eq!(r.sent().len(), 1);
}

#[test]
fn a_stale_approval_never_carries_over_to_the_new_version() {
    let mut r = Rig::load("s1_stale_confirm", 7.0);
    r.enter();
    r.idle();
    assert_eq!(r.screen.notice(), Some(T::Stale));
    r.advance(20.0);
    r.until_shown("v2");
    // Meant for v1, pressed as v2 appeared.
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::Changed));
    assert_eq!(r.sent().len(), 1);
    r.settle();
    r.enter();
    r.idle();
    let versions: Vec<_> = r
        .sent()
        .iter()
        .map(|q| q.expect.blueprint.as_ref().unwrap().version)
        .collect();
    assert_eq!(versions, [1, 2]);
}

#[test]
fn an_undrawn_version_cannot_be_approved() {
    let mut r = Rig::load("s1_stale_confirm", 7.0);
    r.advance(20.0);
    // The third poll from here starts after the second published v2. Nothing is drawn.
    let (end, seen) = (Instant::now() + LIMIT, r.wire.polls.load(SeqCst));
    while r.wire.polls.load(SeqCst) < seen + 3 {
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(2));
    }
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::Changed));
    r.now += Duration::from_secs(5);
    r.enter();
    assert!(r.sent().is_empty());
    // Drawn and left standing, the same key approves v2.
    r.settle();
    r.enter();
    r.idle();
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].expect.blueprint.as_ref().unwrap().version, 2);
}

#[test]
fn violations_block_approval_and_a_sentence_asks_for_a_new_version() {
    let mut r = Rig::load("s1_violations", 7.0);
    assert!(r.draw().contains(ko(T::Violations)));
    r.enter();
    assert!(r.sent().is_empty());
    assert_eq!(r.screen.notice(), Some(T::Violations));

    r.key('e');
    r.settle();
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::Empty));
    r.settle();
    assert!(
        !r.screen
            .handle(Event::Paste("구역을 나눠 주세요\x1b[31m".into()), r.now)
    );
    r.enter();
    r.idle();
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].params,
        ActionParams::BlueprintRevise {
            text: "구역을 나눠 주세요".into()
        }
    );
    r.until_shown("v2");
}

#[test]
fn a_refusal_is_shown_and_nothing_is_repeated() {
    let mut data = scenario("s1_web");
    let refused = scenario("s1_violations")["responses"][0].clone();
    data["responses"] = json!([refused]);
    let mut r = Rig::start(&data, 7.0, OPERATE);
    r.enter();
    r.idle();
    assert_eq!(r.screen.notice(), Some(T::Rejected));
    assert!(r.draw().contains(ko(T::Violations)));
    r.settle();
    assert_eq!(r.sent().len(), 1);
    assert_eq!(r.phase(), GoalPhase::Blueprint);
}

#[test]
fn discarding_a_goal_takes_a_second_enter() {
    let mut r = Rig::load("s0_three_questions", 5.0);
    r.key('c');
    assert!(r.draw().contains(ko(T::AskDiscard)));
    // Too soon after the question appeared.
    r.enter();
    assert!(r.sent().is_empty());
    r.press(KeyCode::Esc);
    assert_eq!(r.screen.notice(), Some(T::Cancelled));
    r.settle();
    r.key('c');
    r.settle();
    r.enter();
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::Phase0Cancel]);
}

fn asks_to_confirm() -> Value {
    let mut data = scenario("s1_web");
    let modal = scenario("s3_arena");
    let ask = modal["responses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["response"]["status"] == "needs_confirm")
        .unwrap();
    let mut first = ask.clone();
    first["match"] = json!({"action": "blueprint_cancel"});
    first["response"]["challenge"]["op"] = json!("blueprint_cancel");
    first["response"]["challenge"]["op_label"]["key"] = json!("action.blueprint_cancel.label");
    let mut second = data["responses"][0].clone();
    second["match"] = json!({"action": "confirm"});
    data["responses"] = json!([first, second]);
    data
}

#[test]
fn the_engines_confirmation_can_be_declined_or_accepted_once() {
    for accept in [false, true] {
        let mut r = Rig::start(&asks_to_confirm(), 7.0, OPERATE);
        r.key('c');
        r.until_shown(ko(T::KeysDialog));
        r.enter();
        assert_eq!(r.sent().len(), 1, "confirmed before it could be read");
        r.settle();
        if accept {
            r.enter();
            r.enter();
            r.idle();
            assert_eq!(
                r.kinds(),
                [ActionKind::BlueprintCancel, ActionKind::Confirm]
            );
        } else {
            r.press(KeyCode::Esc);
            assert_eq!(r.screen.notice(), Some(T::Cancelled));
            r.until("closed dialog", |_| true);
            r.settle();
            assert_eq!(r.kinds(), [ActionKind::BlueprintCancel]);
        }
    }
}

#[test]
fn a_lost_answer_is_reported_unknown_and_never_resent() {
    let mut r = Rig::load("s0_three_questions", 5.0);
    r.wire.lose_answer.store(true, SeqCst);
    r.key('1');
    r.until("loss", |r| !r.screen.connected());
    assert_eq!(r.screen.notice(), Some(T::Unknown));
    let shown = r.draw();
    assert!(shown.contains(ko(T::Offline)));
    assert!(
        !shown.contains(ko(T::AiDecides)),
        "a lost row stayed:\n{shown}"
    );
    for c in ['1', 's', 'c'] {
        r.key(c);
    }
    r.enter();
    r.wire.down.store(false, SeqCst);
    r.until("reconnection", |r| r.screen.connected());
    r.settle();
    // The answer had arrived: the page shows it, and only one request was ever sent.
    assert_eq!(r.screen.open_goal(), Some("G1"));
    assert!(r.draw().contains(ko(T::Answered)));
    assert_eq!(r.kinds(), [ActionKind::Phase0Answer]);
}

#[test]
fn typed_text_survives_a_reconnection_but_not_a_new_stage() {
    let mut r = Rig::load("s0_three_questions", 5.0);
    r.key('4');
    r.key('x');
    r.key('y');
    r.wire.down.store(true, SeqCst);
    r.until("loss", |r| !r.screen.connected());
    r.wire.down.store(false, SeqCst);
    r.until("reconnection", |r| r.screen.connected());
    r.settle();
    assert!(r.draw().contains("xy"));

    // Another terminal finishes the questions.
    let done = ActionRequest::new(
        "other",
        ActionParams::Phase0QuestionsDone {},
        None,
        orch_contract::TargetRef::new(orch_contract::ids::Kind::Goal, "G1").ok(),
        orch_contract::Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    );
    r.mock.lock().unwrap().act(&done).unwrap();
    r.until("closed draft", |r| {
        r.screen.notice() == Some(T::DraftDropped)
    });
    r.settle();
    r.enter();
    assert_eq!(r.kinds(), [ActionKind::Phase0QuestionsDone]);
}

#[test]
fn without_permission_no_key_sends_an_answer() {
    for (level, badge) in [(READ_ONLY, T::ReadOnly), (STOP_ONLY, T::StopOnly)] {
        let mut r = Rig::start(&scenario("s1_web"), 7.0, level);
        assert!(r.draw().contains(ko(badge)));
        for c in ['e', 'c'] {
            r.key(c);
        }
        r.enter();
        assert_eq!(r.screen.notice(), Some(T::NoRights));
        assert!(r.sent().is_empty());
        r.key('!');
        if level == STOP_ONLY {
            r.until("stop", |r| r.kinds() == [ActionKind::Stop]);
        } else {
            assert_eq!(r.screen.notice(), Some(T::NoRights));
            r.settle();
            assert!(r.sent().is_empty());
        }
    }
}

#[test]
fn the_stop_key_works_while_typing_and_over_a_dialog() {
    let mut r = Rig::load("s0_three_questions", 5.0);
    r.key('4');
    assert!(!r.event(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::ALT)));
    assert!(r.sent().is_empty());
    r.key('!');
    r.until("stop", |r| r.kinds() == [ActionKind::Stop]);

    let mut r = Rig::load("s0_three_questions", 5.0);
    r.key('c');
    r.key('!');
    r.until("stop", |r| r.kinds() == [ActionKind::Stop]);
}

#[test]
fn a_lost_lease_and_a_stop_stay_in_view() {
    let mut data = scenario("s1_web");
    data["snapshot"]["engine"]["lease"] = json!("lost");
    let mut r = Rig::start(&data, 7.0, OPERATE);
    assert!(r.draw().contains(ko(T::LeaseGone)));
}

#[test]
fn outside_text_is_labelled_and_cannot_control_the_terminal() {
    let mut data = scenario("s0_three_questions");
    for step in data["script"].as_array_mut().unwrap() {
        if let Some(text) = step.pointer_mut("/event/session/questions/0/prompt/text") {
            *text = json!("\u{1b}[2J무엇을\u{202e} 만들까요?\u{7}");
        }
    }
    let mut r = Rig::start(&data, 5.0, OPERATE);
    let shown = r.draw();
    assert!(shown.contains("무엇을 만들까요?"), "{shown}");
    assert!(!shown.contains(['\u{1b}', '\u{202e}', '\u{7}']) && !shown.contains("[2J"));
    assert!(shown.contains("[모델] 무엇을"));
}

#[test]
fn a_window_too_small_to_read_approves_nothing() {
    let mut r = Rig::load("s1_web", 7.0);
    r.size = (47, 14);
    r.settle();
    r.enter();
    assert!(r.sent().is_empty());
    for (width, height) in [(48, 15), (80, 24), (200, 60)] {
        r.size = (width, height);
        r.settle();
        assert!(r.draw().contains(ko(T::StopKey)));
    }
    for size in [(1, 1), (3, 2), (47, 60), (200, 3)] {
        r.size = size;
        r.draw();
    }
}

#[test]
fn a_long_page_scrolls_to_its_end_and_back() {
    let mut r = Rig::load("s1_web", 7.0);
    r.size = (60, 18);
    let first = r.draw();
    assert!(first.contains(ko(T::MoreBelow)));
    r.press(KeyCode::End);
    let last = r.draw();
    assert!(
        last.contains("M3") && !last.contains(ko(T::MoreBelow)),
        "{last}"
    );
    for _ in 0..80 {
        r.press(KeyCode::Up);
    }
    assert_eq!(r.draw(), first);
}

#[test]
fn leaving_the_page_or_the_screen_sends_nothing() {
    let mut r = Rig::load("s1_web", 7.0);
    r.press(KeyCode::Esc);
    assert_eq!(r.screen.open_goal(), None);
    let home = r.draw();
    assert!(home.contains(ko(T::WaitBlueprint)) && home.contains(ko(T::OpenGoal)));
    // An Enter on the home belongs to the read-only view.
    r.settle();
    r.enter();
    r.key('g');
    r.settle();
    assert_eq!(r.screen.open_goal(), Some("G1"));
    r.press(KeyCode::Esc);
    r.settle();
    assert!(r.event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
    assert!(r.sent().is_empty());
}

#[test]
fn a_countdown_runs_on_the_engines_clock_without_stopping_for_keys() {
    let mut r = Rig::load("s1_auto_countdown", 7.0);
    assert!(r.draw().contains(ko(T::AutoConfirm)));
    r.press(KeyCode::Down);
    r.settle();
    assert!(r.draw().contains(ko(T::AutoConfirm)));
    assert!(r.sent().is_empty());
}

/// The terminal that opened the screen already holds the lease (§22.3).
#[cfg(unix)]
#[test]
fn the_screens_own_connection_asks_for_no_lease() {
    use std::io::{BufRead, BufReader, Write};
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let path = dir.path().join("human");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let mut mock = MockEngine::load("s1_web").unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(LIMIT)).unwrap();
        let mut lines = BufReader::new(stream.try_clone().unwrap());
        loop {
            let mut line = String::new();
            lines.read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            let version = mock.hello().unwrap();
            let result = match request["op"].as_str().unwrap() {
                "ux_hello" => json!({"protocol": 1, "contract_version": version,
                    "contract_match": version == CONTRACT_VERSION, "level": "operate", "reason": "test"}),
                "ux_query" => json!(mock.snapshot().unwrap()),
                "ux_subscribe" => json!({"subscribed": true, "lease": false}),
                op => panic!("unexpected {op}"),
            };
            let reply = json!({"v": 1, "id": request["id"], "ok": true, "result": result});
            stream.write_all(format!("{reply}\n").as_bytes()).unwrap();
            if request["op"] == "ux_subscribe" {
                // Keep the stream open until the client ends it.
                let _ = lines.read_line(&mut line);
                return request["args"]["lease"].clone();
            }
        }
    });
    let watch = orch_tui::link::ForegroundWatch::connect_beside(&path).unwrap();
    assert!(watch.latest_frame().unwrap().writable());
    drop(watch);
    assert_eq!(server.join().unwrap(), json!(false));
}
