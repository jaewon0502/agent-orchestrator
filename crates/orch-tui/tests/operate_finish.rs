//! Screen 5 against the Mock engine: reading a finished goal's briefing and proof, landing it
//! and undoing it, each sent once and only for what is on the screen (DESIGN.md §25.6).
//!
//! `tests/operate.rs` holds the rules every page shares. These cases check them again where a
//! mistake would write to the person's repository.
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use orch_client::{ClientError, EngineClient};
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionResponse, GoalPhase, LandingTarget, Locale,
    MessageKey, Snapshot, UxEvent, ids::Kind,
};
use orch_mock::{MockEngine, scenario_dir};
use orch_tui::{
    i18n::ScreenText as T,
    interaction::terminal::CopyRoute,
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

const LIMIT: Duration = Duration::from_secs(8);
/// Every script here ends with the briefing within this time.
const FINISHED: f64 = 35.0;
const OPERATE: u8 = 0;
const STOP_ONLY: u8 = 1;
const READ_ONLY: u8 = 2;

#[derive(Default)]
struct Wire {
    down: AtomicBool,
    /// The next action reaches the engine but its answer is lost with the connection.
    lose_answer: AtomicBool,
    level: AtomicU8,
    polls: AtomicUsize,
    /// Every query, with its arguments.
    asked: Mutex<Vec<(String, Value)>>,
    /// Replaces the scenario's briefing.
    briefing: Mutex<Option<Value>>,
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
        let reply = self.mock()?.query(name, args);
        let mut asked = self.wire.asked.lock().unwrap();
        asked.push((name.to_owned(), args.clone()));
        // The engine answers about the one file it was asked for. The script holds only the list.
        if let ("diff", Ok(Value::Object(all)), Some(path)) = (name, &reply, args.get("path")) {
            let mut one = all.clone();
            let files = one["files"].as_array_mut().unwrap();
            files.retain(|f| f["path"] == *path);
            return Ok(Value::Object(one));
        }
        let replaced = self.wire.briefing.lock().unwrap().clone();
        match replaced {
            Some(briefing) if name == "briefing" => Ok(briefing),
            _ => reply,
        }
    }
}

type Seen = Arc<Mutex<Vec<String>>>;

struct Rig {
    copied: Seen,
    viewed: Seen,
    screen: Operate,
    mock: Arc<Mutex<MockEngine>>,
    wire: Arc<Wire>,
    now: Instant,
    height: u16,
}

fn scenario(name: &str) -> Value {
    let path = scenario_dir().join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

impl Rig {
    /// The finished goal's page, opened by the person.
    fn open(name: &str) -> Self {
        Self::start(&scenario(name), OPERATE)
    }

    fn start(data: &Value, level: u8) -> Self {
        let mut rig = Self::home(data, level);
        rig.key('g');
        rig.read();
        rig
    }

    fn home(data: &Value, level: u8) -> Self {
        let mut mock = MockEngine::from_json(&data.to_string()).unwrap();
        mock.advance(FINISHED).unwrap();
        let mock = Arc::new(Mutex::new(mock));
        let wire = Arc::new(Wire::default());
        wire.level.store(level, SeqCst);
        let shared = (Arc::clone(&mock), Arc::clone(&wire));
        let now = Instant::now();
        let mut screen = Operate::new(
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
        // No test touches the clipboard or starts a program of the person running it.
        let (copied, viewed) = <(Seen, Seen)>::default();
        let (copies, views) = (Arc::clone(&copied), Arc::clone(&viewed));
        screen.set_copier(move |text| {
            copies.lock().unwrap().push(text.to_owned());
            CopyRoute::Pbcopy
        });
        screen.set_viewer(move |path| {
            views.lock().unwrap().push(path.display().to_string());
            true
        });
        screen.set_state_dir("/work/orch-state".into());
        let mut rig = Self {
            copied,
            viewed,
            screen,
            mock,
            wire,
            now,
            height: 70,
        };
        rig.until("a connection", |r, _| r.screen.connected());
        rig.settle();
        rig
    }

    fn draw(&mut self) -> String {
        self.screen.update(self.now);
        let mut terminal = Terminal::new(TestBackend::new(100, self.height)).unwrap();
        let done = terminal
            .draw(|f| f.render_widget(&self.screen, f.area()))
            .unwrap();
        let (buffer, mut text) = (done.buffer, String::new());
        for y in 0..self.height {
            let mut x = 0;
            while x < 100 {
                let symbol = buffer[(x, y)].symbol();
                text.push_str(symbol);
                x += ratatui::text::Span::raw(symbol).width().max(1) as u16;
            }
            text.push('\n');
        }
        text
    }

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

    fn until(&mut self, what: &str, done: impl Fn(&Self, &str) -> bool) {
        let end = Instant::now() + LIMIT;
        loop {
            let shown = self.draw();
            if done(self, &shown) {
                return;
            }
            assert!(Instant::now() < end, "no {what}:\n{shown}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn until_shown(&mut self, text: T) {
        self.until(ko(text), |_, shown| shown.contains(ko(text)));
    }

    /// Wait for the briefing of the open page and let it stand.
    fn read(&mut self) {
        self.until_shown(T::Results);
        self.settle();
    }

    /// The subscription has taken in everything sent so far. Nothing is drawn meanwhile.
    fn polled(&self) {
        let (end, seen) = (Instant::now() + LIMIT, self.wire.polls.load(SeqCst));
        while self.wire.polls.load(SeqCst) < seen + 3 {
            assert!(Instant::now() < end);
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn press(&mut self, code: KeyCode) {
        let key = KeyEvent::new(code, KeyModifiers::NONE);
        assert!(!self.screen.handle(Event::Key(key), self.now));
    }

    fn key(&mut self, c: char) {
        self.press(KeyCode::Char(c));
    }

    /// Open a menu and wait until its fresh briefing can be acted on.
    fn menu(&mut self, key: char, title: T) {
        self.key(key);
        self.until_shown(title);
        self.polled();
        self.settle();
    }

    fn idle(&mut self) {
        self.until("answer", |r, _| !r.screen.busy());
        self.settle();
    }

    /// Wait for the engine's own question, read it and answer.
    fn answer(&mut self, code: KeyCode) {
        self.until_shown(T::KeysDialog);
        self.settle();
        self.press(code);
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

    fn asked(&self, name: &str) -> Vec<Value> {
        let asked = self.wire.asked.lock().unwrap();
        let of = asked.iter().filter(|(n, _)| n == name);
        of.map(|(_, args)| args.clone()).collect()
    }

    fn landing_banner(&self) -> Option<MessageKey> {
        let mock = self.mock.lock().unwrap();
        let mut banners = mock.state().banners.iter();
        banners
            .find(|b| b.banner_id == "landing:G3")
            .map(|b| b.message.key)
    }
}

/// Whether the page shows this heading. The key help below it can hold the same words.
fn headed(shown: &str, title: T) -> bool {
    shown.lines().any(|line| line.trim() == ko(title))
}

fn ko(text: T) -> &'static str {
    text.text(Locale::Ko)
}

#[test]
fn a_finished_goal_waits_on_the_home_until_the_person_opens_it() {
    let mut r = Rig::home(&scenario("s5_web"), OPERATE);
    assert_eq!(r.screen.open_goal(), None);
    assert!(r.draw().contains(ko(T::WaitFinish)));
    assert!(r.asked("briefing").is_empty());

    r.key('g');
    r.read();
    assert_eq!(r.screen.open_goal(), Some("G3"));
    assert_eq!(r.asked("briefing"), [json!({"briefing_id": "B7"})]);
    // The order of U51: proof first, the person's own repository last.
    let shown = r.draw();
    let order: Vec<_> = [
        T::Proofs,
        T::OneWayChanges,
        T::Results,
        T::TrustedBase,
        T::MyRepo,
    ]
    .iter()
    .map(|t| shown.lines().position(|line| line.trim() == ko(*t)))
    .collect();
    assert!(
        order.is_sorted() && order[0].is_some(),
        "{order:?}\n{shown}"
    );
    // Reading alone acknowledges nothing.
    assert!(r.sent().is_empty());
}

#[test]
fn marking_as_read_names_the_drawn_briefing_and_happens_once() {
    let mut r = Rig::open("s5_web");
    for _ in 0..10 {
        r.key('x');
    }
    r.idle();
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].params,
        ActionParams::BriefingMarkRead {
            briefing_id: "B7".into()
        }
    );
    let target = sent[0].target.as_ref().unwrap();
    assert_eq!((target.kind, target.id.as_str()), (Kind::Briefing, "B7"));
    // The row offers the briefing itself, not this action, so the request names no row.
    assert_eq!(
        (&sent[0].item_id, sent[0].expect.item_version),
        (&None, None)
    );

    r.read();
    r.key('x');
    assert_eq!(r.screen.notice(), Some(T::NotNow));
    assert_eq!(r.sent().len(), 1);
}

#[test]
fn a_text_proof_opens_in_full() {
    let mut r = Rig::open("s5_proof_web");
    r.press(KeyCode::Down);
    r.press(KeyCode::Enter);
    r.until("the chart", |_, shown| shown.contains("stateDiagram-v2"));
    assert_eq!(r.asked("proof_text"), [json!({"artifact_id": "pa-32"})]);
    // Esc goes back to the briefing, not to the home.
    r.press(KeyCode::Esc);
    r.read();
    assert_eq!(r.screen.open_goal(), Some("G3"));
    assert!(r.sent().is_empty());
}

#[test]
fn worker_text_keeps_its_source_and_loses_its_controls() {
    let mut data = scenario("s5_proof_cli");
    data["queries"]["proof_text"]["text"] = json!("first\n\u{1b}[31mred\u{202e}\u{7}\nlast");
    let mut r = Rig::start(&data, OPERATE);
    r.press(KeyCode::Enter);
    r.until("the text", |_, shown| shown.contains("last"));
    let shown = r.draw();
    assert!(shown.contains("first") && shown.contains("red"));
    assert!(!shown.contains(['\u{1b}', '\u{202e}', '\u{7}']));
    let first = shown.lines().find(|line| line.contains("first")).unwrap();
    assert!(first.trim_start().starts_with('['), "no source: {first}");
}

#[test]
fn a_long_briefing_can_be_read_to_its_end() {
    let mut r = Rig::open("s5_web");
    r.height = 18;
    r.settle();
    assert!(!headed(&r.draw(), T::MyRepo));
    for _ in 0..20 {
        r.press(KeyCode::PageDown);
        r.draw();
    }
    assert!(headed(&r.draw(), T::MyRepo));
    r.press(KeyCode::End);
    assert!(headed(&r.draw(), T::MyRepo));
}

#[test]
fn an_unusable_briefing_offers_nothing() {
    for change in [
        |b: &mut Value| b["briefing_id"] = json!("B8"),
        |b: &mut Value| b["goal_id"] = json!("G4"),
        |b: &mut Value| b["period_from"] = json!(1_865_400_000.0),
        |b: &mut Value| b["undo_merge_id"] = json!("C00029"),
    ] {
        let mut data = scenario("s5_undo");
        change(&mut data["queries"]["briefing"]);
        let mut r = Rig::home(&data, OPERATE);
        r.key('g');
        r.until_shown(T::BriefFailed);
        r.settle();
        for c in ['1', '2', '3', '4', 'x'] {
            r.key(c);
            r.settle();
        }
        r.press(KeyCode::Enter);
        assert!(r.sent().is_empty());
    }
}

#[test]
fn landing_asks_for_a_place_and_the_engines_question_before_it_happens_once() {
    let mut r = Rig::open("s5_landing_branch");
    r.menu('2', T::PickLanding);
    assert!(r.sent().is_empty());
    let shown = r.draw();
    assert!(shown.contains(ko(T::LandBranchWhat)));
    // The branch can be another one by now, and only the engine knows it.
    assert!(!shown.contains("orch/G3"), "{shown}");
    // Not one of the offered places.
    r.key('3');
    assert!(!r.screen.busy());
    r.key('1');
    r.key('1');
    r.until_shown(T::KeysDialog);
    // The question has just appeared.
    r.press(KeyCode::Enter);
    assert_eq!(r.kinds(), [ActionKind::LandingApply]);
    r.settle();
    for _ in 0..10 {
        r.press(KeyCode::Enter);
        r.now += Duration::from_millis(40);
        r.draw();
    }
    r.idle();
    let sent = r.sent();
    assert_eq!(
        r.kinds(),
        [ActionKind::LandingApply, ActionKind::Confirm],
        "{sent:?}"
    );
    assert_eq!(
        sent[0].params,
        ActionParams::LandingApply {
            goal_id: "G3".into(),
            target: LandingTarget::Branch,
            branch: None,
        }
    );
    assert_eq!(sent[0].item_id.as_deref(), Some("landing_pending:G3"));
    assert_eq!(sent[0].expect.item_version, Some(1));
    assert_eq!(r.phase(), GoalPhase::Landed);

    // It has landed: there is nothing left to land.
    r.read();
    r.key('2');
    assert_eq!(r.screen.notice(), Some(T::NotNow));
    assert_eq!(r.sent().len(), 2);
}

#[test]
fn a_refused_default_branch_says_where_the_result_went_instead() {
    let mut r = Rig::open("s5_landing_main_refused_dirty");
    r.menu('2', T::PickLanding);
    r.key('2');
    r.answer(KeyCode::Enter);
    r.idle();
    assert_eq!(
        r.sent()[0].params,
        ActionParams::LandingApply {
            goal_id: "G3".into(),
            target: LandingTarget::Main,
            branch: None,
        }
    );
    assert_eq!(
        r.landing_banner(),
        Some(MessageKey::BriefLandingFallbackDirty)
    );
    r.read();
    let shown = r.draw();
    let repo = shown.find(ko(T::MyRepo)).unwrap();
    assert!(shown[repo..].contains("orch/G3"), "{shown}");
    assert!(!shown.contains(ko(T::NotLanded)));
}

#[test]
fn a_goal_that_only_made_its_seed_can_be_landed_without_a_briefing() {
    let mut data = scenario("s5_landing_branch");
    let goal = &mut data["snapshot"]["goals"][0];
    goal["phase"] = json!("seed_only");
    goal["briefing_id"] = json!(null);
    data["responses"][1]["events"][3]["prev"] = json!("seed_only");
    let mut r = Rig::home(&data, OPERATE);
    r.key('g');
    r.until_shown(T::PickLanding);
    assert!(r.draw().contains(ko(T::OnlySeed)));
    r.settle();
    r.key('1');
    r.until_shown(T::KeysDialog);
    r.settle();
    r.press(KeyCode::Enter);
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::LandingApply, ActionKind::Confirm]);
    assert_eq!(r.sent()[0].item_id.as_deref(), Some("landing_pending:G3"));
    assert_eq!(r.phase(), GoalPhase::Landed);

    // The page stays with the engine's word on it, and offers nothing more.
    let shown = r.draw();
    assert!(shown.contains("orch/G3") && !shown.contains(ko(T::PickLanding)));
    r.key('1');
    r.settle();
    assert_eq!(r.sent().len(), 2);
}

#[test]
fn declining_the_engines_question_lands_nothing() {
    let mut r = Rig::open("s5_landing_branch");
    r.menu('2', T::PickLanding);
    r.key('1');
    r.answer(KeyCode::Esc);
    assert_eq!(r.screen.notice(), Some(T::Cancelled));
    r.polled();
    r.settle();
    r.press(KeyCode::Enter);
    r.settle();
    assert_eq!(r.kinds(), [ActionKind::LandingApply]);
    assert_eq!(r.phase(), GoalPhase::Briefing);
}

#[test]
fn a_refused_landing_is_shown_and_not_repeated() {
    let mut data = scenario("s5_landing_branch");
    data["responses"] = json!([{
        "match": {"action": "landing_apply"},
        "response": {"request_id": "", "status": "rejected",
            "error": {"code": "conflict", "message": {"key": "error.conflict"}}},
    }]);
    let mut r = Rig::start(&data, OPERATE);
    r.menu('2', T::PickLanding);
    r.key('1');
    r.idle();
    assert_eq!(r.screen.notice(), Some(T::Rejected));
    r.settle();
    r.press(KeyCode::Enter);
    r.settle();
    assert_eq!(r.kinds(), [ActionKind::LandingApply]);
}

#[test]
fn undoing_the_last_merge_pins_the_merge_that_was_drawn() {
    let mut r = Rig::open("s5_undo");
    r.menu('4', T::PickUndo);
    let shown = r.draw();
    assert!(shown.contains(ko(T::UndoLast)) && shown.contains(ko(T::UndoLastWhat)));
    r.key('1');
    r.answer(KeyCode::Enter);
    r.idle();
    let sent = r.sent();
    assert_eq!(r.kinds(), [ActionKind::UndoLastMerge, ActionKind::Confirm]);
    assert_eq!(sent[0].expect.merge_id.as_deref(), Some("M9"));
    assert_eq!(sent[0].item_id, None);
    let target = sent[0].target.as_ref().unwrap();
    assert_eq!((target.kind, target.id.as_str()), (Kind::Goal, "G3"));

    // The Mock keeps offering M9. The engine knows better, and the refusal ends it.
    r.until_shown(T::PickUndo);
    r.settle();
    r.key('1');
    r.idle();
    assert_eq!(r.screen.notice(), Some(T::Stale));
    r.settle();
    assert_eq!(r.sent().len(), 3);
}

/// Another card of the goal merges `after` seconds from the end of the script.
fn merges_later(after: f64) -> Value {
    let mut data = scenario("s5_undo");
    let script = data["script"].as_array_mut().unwrap();
    let mut merged = script[0].clone();
    assert_eq!(merged["event"]["card"]["state"], "merged");
    merged["event"]["card"]["card_id"] = json!("C00030");
    merged["after_s"] = json!(FINISHED + after);
    script.push(merged);
    data
}

#[test]
fn a_new_last_merge_stops_the_undo_chosen_for_the_old_one() {
    let data = merges_later(5.0);
    let mut r = Rig::start(&data, OPERATE);
    r.menu('4', T::PickUndo);
    let mut next = data["queries"]["briefing"].clone();
    next["undo_merge_id"] = json!("M10");
    next["stats"]["merges"] = json!(10);
    *r.wire.briefing.lock().unwrap() = Some(next);
    r.mock.lock().unwrap().advance(10.0).unwrap();
    r.polled();
    // Meant for M9, which is still the one on the screen.
    r.key('1');
    assert!(!r.screen.busy());
    assert_eq!(r.screen.notice(), Some(T::Changed));
    assert!(r.sent().is_empty());

    let merges = format!("{} 10", ko(T::Merges));
    r.until("the new merge", |_, shown| shown.contains(&merges));
    r.key('1');
    assert!(r.sent().is_empty(), "sent before it could be read");
    r.settle();
    r.key('1');
    r.until("the request", |r, _| !r.sent().is_empty());
    assert_eq!(r.sent()[0].expect.merge_id.as_deref(), Some("M10"));
}

#[test]
fn undoing_the_goal_is_its_own_choice_and_leaves_the_page() {
    let mut r = Rig::open("s5_undo_goal");
    r.menu('4', T::PickUndo);
    // The sentence wraps, so look for its beginning.
    let what: String = ko(T::UndoGoalWhat).chars().take(12).collect();
    assert!(r.draw().contains(&what));
    r.key('2');
    r.answer(KeyCode::Enter);
    r.until("the goal to run again", |r, _| {
        r.phase() == GoalPhase::Running
    });
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::UndoGoal, ActionKind::Confirm]);
    let shown = r.draw();
    assert!(!shown.contains(ko(T::PickUndo)) && !shown.contains(ko(T::Results)));
}

#[test]
fn without_the_right_to_operate_the_briefing_stays_readable() {
    // Stop-only and read-only connections may not even query, so nothing can be chosen.
    for level in [STOP_ONLY, READ_ONLY] {
        let mut r = Rig::home(&scenario("s5_landing_branch"), level);
        r.key('g');
        r.until_shown(T::BriefFailed);
        r.settle();
        for c in ['2', '1', '4', 'x'] {
            r.key(c);
            r.settle();
        }
        assert!(r.sent().is_empty());
    }
    // Rights lost while a menu is open.
    let mut r = Rig::open("s5_landing_branch");
    r.menu('2', T::PickLanding);
    r.wire.level.store(READ_ONLY, SeqCst);
    r.polled();
    r.key('1');
    assert_eq!(r.screen.notice(), Some(T::NoRights));
    r.settle();
    assert!(r.sent().is_empty());
}

#[test]
fn losing_the_rights_retires_the_engines_question() {
    let mut r = Rig::open("s5_undo");
    r.menu('4', T::PickUndo);
    r.key('1');
    r.until_shown(T::KeysDialog);
    r.settle();
    r.wire.level.store(STOP_ONLY, SeqCst);
    r.polled();
    r.press(KeyCode::Enter);
    r.polled();
    r.settle();
    r.wire.level.store(OPERATE, SeqCst);
    r.polled();
    r.settle();
    r.press(KeyCode::Enter);
    r.settle();
    assert_eq!(r.kinds(), [ActionKind::UndoLastMerge]);
}

#[test]
fn a_lost_answer_is_unknown_and_the_landing_is_not_sent_again() {
    let mut r = Rig::open("s5_landing_branch");
    r.menu('2', T::PickLanding);
    r.key('1');
    r.until_shown(T::KeysDialog);
    r.settle();
    r.wire.lose_answer.store(true, SeqCst);
    r.press(KeyCode::Enter);
    r.until("the loss", |r, _| !r.screen.connected());
    assert_eq!(r.screen.notice(), Some(T::Unknown));
    let shown = r.draw();
    assert!(!shown.contains(ko(T::PickLanding)) && !shown.contains(ko(T::Results)));

    let read = r.asked("briefing").len();
    r.wire.down.store(false, SeqCst);
    r.now += Duration::from_secs(2);
    r.until("a new briefing", |r, _| {
        r.screen.connected() && r.asked("briefing").len() > read
    });
    r.settle();
    r.press(KeyCode::Enter);
    r.settle();
    assert_eq!(r.kinds(), [ActionKind::LandingApply, ActionKind::Confirm]);
    // The engine had carried it out, and the page now says so.
    assert_eq!(r.phase(), GoalPhase::Landed);
}

#[test]
fn a_held_key_repeats_nothing() {
    let mut r = Rig::open("s5_undo");
    r.menu('u', T::PickUndo);
    let held =
        KeyEvent::new_with_kind(KeyCode::Char('1'), KeyModifiers::NONE, KeyEventKind::Repeat);
    for _ in 0..10 {
        assert!(!r.screen.handle(Event::Key(held), r.now));
        r.settle();
    }
    assert!(r.sent().is_empty());
}

#[test]
fn a_follow_up_is_made_only_with_its_sentence() {
    let mut data = scenario("s5_web");
    let draft = data["responses"][1]["events"][1]["session"]["folder"].clone();
    data["queries"]["folder"] = draft;
    let mut r = Rig::start(&data, OPERATE);
    r.key('3');
    r.until_shown(T::AskGoal);
    r.settle();
    assert!(r.sent().is_empty());
    // Esc leads back to the finished goal, and no goal without a name is left behind.
    r.press(KeyCode::Esc);
    r.settle();
    assert_eq!(r.screen.open_goal(), Some("G3"));
    assert!(headed(&r.draw(), T::Proofs));
    assert!(r.sent().is_empty());

    r.key('3');
    r.until("the folder", |_, shown| {
        shown.contains(ko(T::NewGoal)) && shown.contains("/work/demo")
    });
    for c in "마감일 정렬".chars() {
        r.key(c);
    }
    r.settle();
    r.press(KeyCode::Enter);
    r.press(KeyCode::Enter);
    r.until("the goal", |r, _| r.sent().len() == 2);
    r.polled();
    let sent = r.sent();
    // The engine opens the draft that goes on from the goal, and the sentence fills it.
    assert!(matches!(&sent[0].params, ActionParams::GoalFollowup { goal_id } if goal_id == "G3"));
    assert!(matches!(
        &sent[1].params,
        ActionParams::Phase0Start { text, folder_choice, .. }
            if text == "마감일 정렬" && folder_choice == "here"
    ));
    assert_eq!(sent.len(), 2);
}

#[test]
fn a_follow_up_that_is_refused_keeps_the_sentence() {
    let mut data = scenario("s5_web");
    let draft = data["responses"][1]["events"][1]["session"]["folder"].clone();
    data["queries"]["folder"] = draft;
    data["responses"] = json!([{
        "match": {"action": "goal_followup"},
        "response": {"request_id": "", "status": "rejected",
            "error": {"code": "refused", "message": {"key": "error.refused"}}},
    }]);
    let mut r = Rig::start(&data, OPERATE);
    r.key('3');
    r.until("the folder", |_, shown| shown.contains("/work/demo"));
    for c in "sort".chars() {
        r.key(c);
    }
    r.settle();
    r.press(KeyCode::Enter);
    r.idle();
    assert_eq!(r.screen.notice(), Some(T::Rejected));
    assert_eq!(r.kinds(), [ActionKind::GoalFollowup]);
    assert!(r.draw().contains("sort"));
}

#[test]
fn a_follow_up_needs_the_briefings_offer() {
    let mut data = scenario("s5_web");
    let actions = data["queries"]["briefing"]["actions"].as_array_mut();
    actions.unwrap().retain(|a| a["action"] != "goal_followup");
    let mut r = Rig::start(&data, OPERATE);
    r.key('3');
    assert_eq!(r.screen.notice(), Some(T::NotNow));
    assert!(r.sent().is_empty());
}

#[test]
fn landing_has_a_key_only_while_something_is_left_to_land() {
    // The help below the page wraps.
    let squash = |text: &str| text.split_whitespace().collect::<String>();
    let mut data = scenario("s5_landing_branch");
    data["script"] = json!([]);
    for left in [true, false] {
        if !left {
            let rows = data["snapshot"]["todo"]["fyi"].as_array_mut().unwrap();
            rows.retain(|row| row["kind"] != "landing_pending");
        }
        let mut r = Rig::start(&data, OPERATE);
        let shown = squash(&r.draw());
        assert_eq!(shown.contains(&squash(ko(T::KeysFinish))), left, "{shown}");
        assert_eq!(shown.contains(&squash(ko(T::KeysFinished))), !left);
        r.key('2');
        assert_eq!(r.draw().contains(ko(T::PickLanding)), left);
        assert!(r.sent().is_empty());
    }
}

/// A person reads first what the checks rest on (§25.6). The engine gives the order and the kinds.
#[test]
fn the_changes_name_the_kind_of_their_cards_in_the_engines_order() {
    let mut r = Rig::open("s5_requirements");
    r.key('d');
    r.until("the files", |_, shown| shown.contains("src/filter.ts"));
    let shown = r.draw();
    let at = |text: &str| {
        shown
            .find(text)
            .unwrap_or_else(|| panic!("no {text}: {shown}"))
    };
    assert!(at("tests/filter.spec.ts") < at("src/filter.ts"));
    let line = |path: &str| shown.lines().find(|l| l.contains(path)).unwrap().to_owned();
    assert!(line("tests/filter.spec.ts").contains(ko(T::ChangeTest)));
    assert!(line("src/filter.ts").contains(ko(T::ChangeBuild)));
}

#[test]
fn the_changes_list_opens_one_file_and_steps_back_to_it() {
    let mut r = Rig::open("s5_web");
    r.key('1');
    r.until("the files", |_, shown| shown.contains("data/places.json"));
    assert_eq!(r.asked("diff"), [json!({"goal_id": "G3"})]);
    // Only the selected file shows its text, and a cut list says so.
    let shown = r.draw();
    assert!(shown.contains("MapView({ places }") && !shown.contains(r#""cat": "분식""#));
    assert!(shown.contains(ko(T::DiffCut)) && shown.contains("+252 −40"));

    r.press(KeyCode::Down);
    assert!(r.draw().contains(r#""cat": "분식""#));
    r.press(KeyCode::Enter);
    r.until("one file", |_, shown| {
        shown.contains(r#""cat": "분식""#) && !shown.contains("MapView")
    });
    assert_eq!(
        r.asked("diff")[1..],
        [json!({"goal_id": "G3", "path": "data/places.json"})]
    );
    r.press(KeyCode::Esc);
    r.until("the same row", |_, shown| {
        shown.contains("▸ data/places.json")
    });
    r.press(KeyCode::Esc);
    r.read();
    assert!(headed(&r.draw(), T::Proofs));
    assert!(r.sent().is_empty(), "reading changes nothing");
}

#[test]
fn an_unusable_diff_shows_no_file() {
    // A path that leaves the repository, and one listed twice.
    for fault in ["../secret", "src/map/MapView.tsx"] {
        let mut data = scenario("s5_web");
        data["queries"]["diff"]["files"][1]["path"] = json!(fault);
        let mut r = Rig::start(&data, OPERATE);
        r.key('1');
        r.until_shown(T::DiffFailed);
        assert!(!r.draw().contains("MapView"), "{fault}");
        r.settle();
        r.press(KeyCode::Enter);
        r.polled();
        assert_eq!(r.asked("diff").len(), 1, "nothing to open");
    }
}

#[test]
fn changed_code_names_its_source_and_loses_its_controls() {
    let mut data = scenario("s5_web");
    data["queries"]["diff"]["files"][0]["hunks"]["text"] = json!("+if x {\n+  go()\u{7}\u{202e}");
    let mut r = Rig::start(&data, OPERATE);
    r.key('d');
    r.until("the text", |_, shown| shown.contains("+  go()"));
    let shown = r.draw();
    assert!(shown.contains("[작업자] +if x {"));
    assert!(!shown.contains('\u{7}') && !shown.contains('\u{202e}'));
}

#[test]
fn only_what_the_engine_gave_as_a_command_or_an_address_can_be_copied() {
    let mut data = scenario("s5_web");
    let web = &mut data["queries"]["briefing"]["outputs"][0];
    web["url"] = json!("http://127.0.0.1:5173/\u{202e}gpj");
    let command = web["run"]["display"].as_str().unwrap().to_owned();
    let mut r = Rig::start(&data, OPERATE);
    r.key('5');
    r.until_shown(T::PickCopy);
    r.settle();
    let shown = r.draw();
    assert!(shown.contains(&format!("1  {command}")), "{shown}");
    // It would be copied otherwise than it reads.
    assert!(!shown.contains("5173"), "{shown}");
    r.key('9');
    assert_eq!(r.screen.notice(), None);
    r.key('1');
    assert_eq!(r.screen.notice(), Some(T::Copied));
    assert_eq!(*r.copied.lock().unwrap(), [command]);
    assert!(r.sent().is_empty(), "copying asks nothing of the engine");
}

#[test]
fn a_screenshot_is_asked_for_once_by_its_id() {
    let mut r = Rig::open("s5_proof_web");
    r.key('o');
    r.key('o');
    r.idle();
    assert_eq!(r.screen.notice(), Some(T::PictureOpened));
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    let ActionParams::ProofOpen { artifact_id } = &sent[0].params else {
        panic!("{sent:?}");
    };
    assert_eq!(artifact_id, "pa-31");
    let file = "/work/orch-state/proofs/G3/map-filter-detail.png";
    assert_eq!(*r.viewed.lock().unwrap(), [file]);

    // The chart below it is text: it is read here and never handed to a program.
    r.press(KeyCode::Down);
    r.key('o');
    r.until("the chart", |_, shown| shown.contains("stateDiagram-v2"));
    assert_eq!((r.sent().len(), r.viewed.lock().unwrap().len()), (1, 1));
}

#[test]
fn an_engine_that_does_not_open_screenshots_refuses_and_nothing_opens() {
    // The engine of main answers like this until it carries out the action.
    let mut data = scenario("s5_proof_web");
    data["responses"] = json!([{
        "match": {"action": "proof_open"},
        "response": {"request_id": "", "status": "rejected",
            "error": {"code": "refused", "message": {"key": "error.refused"}}},
    }]);
    let mut r = Rig::start(&data, OPERATE);
    r.key('o');
    r.idle();
    assert_eq!(r.screen.notice(), Some(T::Rejected));
    assert_eq!(r.kinds(), [ActionKind::ProofOpen]);
    assert!(r.viewed.lock().unwrap().is_empty());
    assert!(r.screen.connected());
}
