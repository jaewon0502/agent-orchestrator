//! Screen 4 on the Mock engine: what a running goal waits for, the answers to a hold, and that
//! each leaves once, only for what was drawn (DESIGN.md §25.5, §26.4, §26.7).
//!
//! The screen's clock is virtual, as in `operate.rs`: `Rig::until` waits for a result of the
//! subscription thread, never for a time.
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use orch_client::{ClientError, EngineClient};
use orch_contract::{
    ActionKind, ActionParams as P, ActionRequest, ActionResponse, CardState, EngineState, Locale,
    Snapshot, TodoKind, UxEvent,
};
use orch_mock::{MockEngine, scenario_dir};
use orch_tui::{
    i18n::ScreenText as T,
    interaction::terminal::CopyRoute,
    link::{EngineLink, LinkAccess},
    maedeup::operate::{Job, Operate},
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
const READ_ONLY: u8 = 2;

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

    /// The engine's own question is on the screen and was there long enough.
    fn asked(&mut self) {
        self.until_shown(ko(T::KeysDialog));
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

/// The scenario with `accept` as the answer to its confirmation `id`.
fn confirms(name: &str, id: &str) -> Value {
    let mut data = scenario(name);
    data["responses"].as_array_mut().unwrap().push(json!({
        "match": {"action": "confirm", "params": {"challenge_id": id}},
        "response": {"request_id": "", "status": "done"}
    }));
    data
}

fn card(s: &Snapshot, id: &str) -> CardState {
    s.cards.iter().find(|c| c.card_id == id).unwrap().state
}

/// Every answer to a hold names the row that was read.
fn bound(r: &ActionRequest, item: &str, version: i64) {
    assert_eq!(r.item_id.as_deref(), Some(item));
    assert_eq!(r.expect.item_version, Some(version));
    assert_eq!(
        r.target.as_ref().map(|t| t.id.as_str()),
        item.split_once(':').map(|(_, id)| id)
    );
}

#[test]
fn a_hint_reaches_the_next_attempt_after_a_human_confirmation() {
    let mut r = Rig::load("hold_three_strikes", 13.0);
    assert_eq!(r.screen.open_goal(), Some("G1"));
    assert!(r.draw().contains(ko(T::DecideNow)));
    r.diagnose();
    let shown = r.draw();
    assert!(shown.contains(ko(T::Dependents)) && shown.contains("test_login_rejects"));
    assert!(r.sent().is_empty(), "reading a hold sent something");

    r.key('1');
    r.settle();
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::Empty));
    for c in "401로 답하기".chars() {
        r.key(c);
    }
    r.settle();
    r.enter();
    r.asked();
    assert!(r.draw().contains(ko(T::HumanOnly)));
    r.enter();
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::HoldRetryHint, ActionKind::Confirm]);
    let sent = r.sent();
    bound(&sent[0], "unhold:C00014", 1);
    assert_eq!(
        sent[0].params,
        P::HoldRetryHint {
            card_id: "C00014".into(),
            hint: "401로 답하기".into()
        }
    );
}

#[test]
fn the_recommended_route_comes_first_and_its_effect_closes_the_hold() {
    // The scenario accepts the hint's confirmation: here the same one accepts the route's.
    let mut data = scenario("hold_three_strikes");
    data["responses"][3]["match"]["params"]["challenge_id"] = json!("ch-1");
    let mut r = Rig::start(&data, 13.0, OPERATE);
    r.diagnose();
    // One key, three routes: the key alone chooses none.
    r.key('2');
    assert_eq!(r.screen.notice(), Some(T::PickAnswer));
    assert!(r.sent().is_empty());
    assert!(r.draw().contains(ko(T::Recommended)));
    // Below the hint, the recommended route is the first of them.
    r.press(KeyCode::Down);
    r.settle();
    r.enter();
    r.asked();
    r.enter();
    r.idle();
    let sent = r.sent();
    assert_eq!(r.kinds(), [ActionKind::HoldRetryRoute, ActionKind::Confirm]);
    assert_eq!(
        sent[0].params,
        P::HoldRetryRoute {
            card_id: "C00014".into(),
            offering_id: "offering-b".into()
        }
    );
    bound(&sent[0], "unhold:C00014", 1);
    assert_eq!(card(&r.state(), "C00014"), CardState::Ready);
    r.until_shown(ko(T::NothingToDecide));
}

#[test]
fn skipping_a_card_can_be_declined_or_accepted_once() {
    for accept in [false, true] {
        let mut r = Rig::start(&confirms("hold_blocked", "ch-1"), 16.0, OPERATE);
        r.diagnose();
        // `3` also names editing the card, which has `v` here.
        r.key('3');
        r.until_shown(ko(T::KeysDialog));
        r.enter();
        assert_eq!(r.sent().len(), 1, "confirmed before it could be read");
        r.settle();
        if accept {
            for _ in 0..10 {
                r.enter();
                r.now += Duration::from_millis(40);
            }
            r.idle();
            assert_eq!(r.kinds(), [ActionKind::HoldSkipCard, ActionKind::Confirm]);
        } else {
            r.press(KeyCode::Esc);
            assert_eq!(r.screen.notice(), Some(T::Cancelled));
            r.settle();
            r.settle();
            assert_eq!(r.kinds(), [ActionKind::HoldSkipCard]);
        }
        bound(&r.sent()[0], "unhold:C00012", 1);
    }
}

#[test]
fn a_person_repairs_the_card_in_the_folder_the_engine_opens() {
    let here = tempfile::tempdir().unwrap();
    let mut data = scenario("hold_blocked");
    let opened = &mut data["responses"][2]["response"]["result"];
    opened["path"] = json!(here.path());
    opened["put_back"] = json!(["conftest.py", "pyproject.toml"]);
    opened["put_back_left_out"] = json!(3);
    opened["moved_to"] = json!("/work/human/C00012.1");
    let mut r = Rig::start(&data, 16.0, OPERATE);
    r.diagnose();
    // Until the folder is open its way back is only named as the next step.
    let done = "직접 수정 완료";
    let next = ko(T::ThenDone).replace("{next}", done);
    let shown = r.draw();
    assert!(shown.contains(&next), "{shown}");
    assert_eq!(shown.matches(done).count(), 1, "{shown}");
    r.key('6');
    r.settle();
    assert!(r.sent().is_empty() && r.screen.cursor().is_none());
    r.key('4');
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::HoldOpenWorkspace]);

    // The person's editor opens it once.
    let job = r.screen.take_edit().expect("nothing to open");
    assert!(matches!(&job, Job::Folder(path) if path == here.path()));
    assert!(r.screen.take_edit().is_none());
    r.screen.edited(Ok(Some(vec![])), r.now);
    assert_eq!(r.screen.notice(), Some(T::FolderClosed));
    // What orch did to the folder before it was opened is said once the screen is back.
    let shown = r.draw();
    assert!(shown.contains("보호 파일 5개"), "{shown}");
    assert!(shown.contains("/work/human/C00012.1"), "{shown}");
    r.until_shown(&format!("6  {done}"));
    assert!(!r.draw().contains(&next));
    r.settle();
    r.key('6');
    r.settle();
    assert!(r.draw().contains(ko(T::AskNote)));
    for c in "시간만 늘렸어요".chars() {
        r.key(c);
    }
    r.settle();
    r.enter();
    r.asked();
    let P::HoldWorkspaceDone { note, .. } = &r.sent()[1].params else {
        panic!("{:?}", r.sent())
    };
    assert_eq!(note.as_deref(), Some("시간만 늘렸어요"));
    r.enter();
    r.idle();
    assert!(r.screen.cursor().is_none(), "the note went out");
    assert_eq!(
        r.kinds(),
        [
            ActionKind::HoldOpenWorkspace,
            ActionKind::HoldWorkspaceDone,
            ActionKind::Confirm
        ]
    );
    assert_eq!(card(&r.state(), "C00012"), CardState::Checking);
    r.until_shown(ko(T::NothingToDecide));
}

#[test]
fn a_fix_without_a_note_goes_out_with_enter_alone() {
    let mut r = Rig::load("hold_blocked", 16.0);
    r.diagnose();
    r.key('4');
    r.idle();
    r.until_shown("6  직접 수정 완료");
    r.settle();
    r.key('6');
    r.settle();
    r.press(KeyCode::Esc);
    r.settle();
    assert_eq!(r.sent().len(), 1, "Esc hands nothing in");
    r.key('6');
    r.settle();
    r.enter();
    r.asked();
    let sent = r.sent();
    assert!(
        matches!(&sent[1].params, P::HoldWorkspaceDone { note: None, .. }),
        "{sent:?}"
    );
}

#[test]
fn a_folder_on_another_computer_is_only_named() {
    let mut r = Rig::load("hold_blocked", 16.0);
    r.diagnose();
    r.key('4');
    r.idle();
    // The terminal is not lent for it, and no editor is to blame.
    assert!(r.screen.take_edit().is_none());
    assert_eq!(r.screen.notice(), Some(T::FolderElsewhere));
    let shown = r.draw();
    assert_eq!(
        shown.matches("/work/orch-state/human/C00012").count(),
        2,
        "{shown}"
    );
}

#[test]
fn esc_goes_back_one_level_at_a_time_and_sends_nothing() {
    let mut r = Rig::load("hold_three_strikes", 13.0);
    r.diagnose();
    r.press(KeyCode::Down);
    r.press(KeyCode::Esc);
    assert!(r.draw().contains(ko(T::DecideNow)));
    r.press(KeyCode::Esc);
    assert_eq!(r.screen.open_goal(), None);
    assert!(r.sent().is_empty());
}

#[test]
fn a_new_plan_is_accepted_from_the_row_that_shows_it() {
    let mut r = Rig::load("s4_premise_review", 901.0);
    let shown = r.draw();
    assert!(shown.contains(ko(T::Premise)) && shown.contains(ko(T::Replan)));
    r.enter();
    r.asked();
    assert!(r.draw().contains(ko(T::HumanOnly)));
    r.enter();
    r.idle();
    assert_eq!(
        r.kinds(),
        [ActionKind::HoldAcceptReplan, ActionKind::Confirm]
    );
    bound(&r.sent()[0], "unhold:C00014", 1);

    // The same row also opens its diagnosis, and the plan can be accepted there.
    let mut r = Rig::load("s4_premise_review", 901.0);
    r.key('d');
    r.until_shown(ko(T::Tries));
    r.settle();
    assert!(r.sent().is_empty());
    r.enter();
    r.asked();
    bound(&r.sent()[0], "unhold:C00014", 1);
}

#[test]
fn a_criteria_weakening_plan_says_so() {
    let mut r = Rig::load("s4_premise_amendment_weaken", 601.0);
    assert!(r.draw().contains(ko(T::Weakens)));
}

#[test]
fn a_hold_that_changed_after_it_was_drawn_gets_no_answer() {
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
    let mut r = Rig::start(&data, 16.0, OPERATE);
    r.diagnose();
    r.advance(20.0);
    // The link has the new row before the screen draws it.
    thread::sleep(Duration::from_millis(600));
    r.key('3');
    assert_eq!(r.screen.notice(), Some(T::Changed));
    r.key('3');
    assert!(r.sent().is_empty());
    r.settle();
    r.settle();
    r.key('3');
    r.asked();
    bound(&r.sent()[0], "unhold:C00012", 2);
}

#[test]
fn a_refused_answer_is_shown_and_not_repeated() {
    let mut data = scenario("hold_blocked");
    data["responses"] = json!([]);
    let mut r = Rig::start(&data, 16.0, OPERATE);
    r.diagnose();
    r.key('3');
    r.idle();
    assert_eq!(r.screen.notice(), Some(T::Rejected));
    r.settle();
    assert_eq!(r.kinds(), [ActionKind::HoldSkipCard]);
    assert_eq!(card(&r.state(), "C00012"), CardState::Held);
}

#[test]
fn a_lost_answer_is_unknown_and_the_hold_is_read_again_after_reconnecting() {
    let mut r = Rig::load("hold_blocked", 16.0);
    r.diagnose();
    r.wire.lose_answer.store(true, SeqCst);
    r.key('3');
    r.until("loss", |r| !r.screen.connected());
    assert_eq!(r.screen.notice(), Some(T::Unknown));
    let shown = r.draw();
    assert!(!shown.contains("C00012"), "a lost row stayed:\n{shown}");
    for c in ['3', '4', '1'] {
        r.key(c);
    }
    r.wire.down.store(false, SeqCst);
    r.until("reconnection", |r| r.screen.connected());
    r.until_shown(ko(T::Tries));
    r.settle();
    assert_eq!(r.kinds(), [ActionKind::HoldSkipCard]);
}

#[test]
fn without_permission_no_key_answers_a_hold_or_pauses() {
    for level in [READ_ONLY, STOP_ONLY] {
        let mut r = Rig::start(&scenario("hold_blocked"), 16.0, level);
        r.key('p');
        assert_eq!(r.screen.notice(), Some(T::NoRights));
        r.enter();
        r.settle();
        r.settle();
        for c in ['1', '3', '4'] {
            r.key(c);
            r.settle();
        }
        r.enter();
        assert!(r.sent().is_empty());
    }
    // The permission ends while the diagnosis is open.
    let mut r = Rig::load("hold_blocked", 16.0);
    r.diagnose();
    r.wire.level.store(READ_ONLY, SeqCst);
    r.until_shown(ko(T::ReadOnly));
    r.settle();
    r.key('3');
    assert_eq!(r.screen.notice(), Some(T::NoRights));
    assert!(r.sent().is_empty());
}

#[test]
fn a_lease_lost_behind_the_drawn_page_stops_the_key() {
    let mut data = scenario("hold_blocked");
    let mut engine = data["snapshot"]["engine"].clone();
    engine["state"] = json!("paused");
    engine["paused_reason"] = json!("lease_lost");
    engine["lease"] = json!("lost");
    data["script"]
        .as_array_mut()
        .unwrap()
        .push(json!({"after_s": 30.0, "event": {"kind": "engine_health", "engine": engine}}));
    let mut r = Rig::start(&data, 16.0, OPERATE);
    r.diagnose();
    r.advance(20.0);
    thread::sleep(Duration::from_millis(600));
    r.key('3');
    assert_eq!(r.screen.notice(), Some(T::Changed));
    assert!(r.sent().is_empty());
    assert!(r.draw().contains(ko(T::LeaseGone)));
}

#[test]
fn failed_proof_is_collected_again_and_then_gets_a_card() {
    let mut r = Rig::load("s4_proof_failed", 21.0);
    r.key('r');
    r.key('r');
    r.idle();
    // The rerun failed too. An Enter now is about the new bundle.
    r.settle();
    r.enter();
    r.enter();
    r.idle();
    let sent = r.sent();
    assert_eq!(
        sent.iter().map(|q| q.params.clone()).collect::<Vec<_>>(),
        [
            P::ProofRerun {
                bundle_id: "b1".into()
            },
            P::ProofFixCard {
                bundle_id: "b2".into()
            }
        ]
    );
    bound(&sent[0], "proof_failed:G1", 1);
    bound(&sent[1], "proof_failed:G1", 2);
    r.until_shown(ko(T::NothingToDecide));
}

/// The list itself says why a proof failed. Its full text is one key away.
#[test]
fn a_failed_proof_shows_the_end_of_what_it_said() {
    let mut data = scenario("s4_proof_failed");
    let said = "listening on 8000\nGET /api/places\n[stderr]\nKeyError: 'lat'\n[exit 1]";
    fn put(value: &mut serde_json::Value, said: &str) {
        match value {
            serde_json::Value::Object(map) => {
                if map.get("status") == Some(&json!("fail")) && map.contains_key("excerpt") {
                    map["excerpt"]["text"] = json!(said);
                }
                map.values_mut().for_each(|v| put(v, said));
            }
            serde_json::Value::Array(list) => list.iter_mut().for_each(|v| put(v, said)),
            _ => {}
        }
    }
    put(&mut data, said);
    let mut r = Rig::start(&data, 21.0, OPERATE);
    r.key('d');
    r.until_shown("KeyError: 'lat'");
    let page = r.draw();
    assert!(page.contains("[exit 1]"), "{page}");
    assert!(!page.contains("listening on 8000"), "{page}");
}

/// §23.1: a goal with one model waits for this answer, and only this row can give it.
#[test]
fn the_row_of_a_goal_with_one_model_lets_that_model_judge_it() {
    let mut r = Rig::load("home_single_judge_accepted", 0.0);
    assert_eq!(r.screen.open_goal(), Some("G1"));
    r.key('a');
    r.asked();
    assert!(!r.draw().contains(ko(T::HumanOnly)));
    r.enter();
    r.idle();
    assert_eq!(
        r.kinds(),
        [ActionKind::GoalAcceptSingleJudge, ActionKind::Confirm]
    );
    let sent = r.sent();
    assert_eq!(
        sent[0].params,
        P::GoalAcceptSingleJudge {
            goal_id: "G1".into()
        }
    );
    bound(&sent[0], "no_cross_verifier:G1", 1);
    assert!(r.state().goals[0].single_judge.is_some());
    r.until_shown(ko(T::NothingToDecide));
}

#[test]
fn a_failed_proof_without_its_bundle_offers_no_decision() {
    let mut data = scenario("s4_proof_failed");
    for step in data["script"].as_array_mut().unwrap() {
        if let Some(item) = step["event"].get_mut("item") {
            item.as_object_mut().unwrap().remove("proof");
        }
    }
    let mut r = Rig::start(&data, 21.0, OPERATE);
    r.key('r');
    assert_eq!(r.screen.notice(), Some(T::Unsupported));
    r.settle();
    r.enter();
    r.settle();
    assert!(r.sent().is_empty());
}

#[test]
fn p_pauses_and_lifts_exactly_that_pause() {
    let mut r = Rig::load("home_stopped", 0.0);
    r.key('ㅔ');
    r.idle();
    assert_eq!(r.state().engine.state, EngineState::Paused);
    r.key('p');
    r.idle();
    let sent = r.sent();
    assert_eq!(r.kinds(), [ActionKind::Pause, ActionKind::Resume]);
    assert!(sent[0].item_id.is_none() && sent[0].target.is_none());
    assert_eq!(sent[1].item_id.as_deref(), Some("resume_pause:all"));
    assert_eq!(r.state().engine.state, EngineState::Running);
    // The stop of one card is another row and stays.
    assert_eq!(r.state().engine.stops.len(), 1);
}

#[test]
fn one_stopped_card_resumes_without_a_question() {
    let mut r = Rig::load("home_stopped", 0.0);
    r.enter();
    r.idle();
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].params,
        P::Resume {
            scope: "card".into(),
            target: Some("C00024".into())
        }
    );
    bound(&sent[0], "resume_scope:C00024", 1);
    assert_eq!(card(&r.state(), "C00024"), CardState::Waiting);
}

#[test]
fn lifting_a_full_stop_asks_the_person_and_p_does_not() {
    let mut r = Rig::load("home_stopped", 0.0);
    r.key('!');
    r.until("the stop", |r| r.kinds() == [ActionKind::Stop]);
    r.until("the stop on the screen", |r| {
        !r.screen.busy() && r.screen.notice() == Some(T::StopDone)
    });
    r.settle();
    r.settle();
    r.key('p');
    assert_eq!(r.screen.notice(), Some(T::NotNow));
    let at = r.state().todo.decide_now;
    let row = at.iter().position(|i| i.kind == TodoKind::ResumeAll);
    for _ in 0..row.unwrap() {
        r.press(KeyCode::Down);
    }
    r.settle();
    r.enter();
    r.asked();
    assert!(r.draw().contains(ko(T::HumanOnly)));
    assert_eq!(r.sent().len(), 2);
    r.enter();
    r.idle();
    assert_eq!(
        r.kinds(),
        [ActionKind::Stop, ActionKind::Resume, ActionKind::Confirm]
    );
    assert_eq!(r.state().engine.state, EngineState::Running);
}

#[test]
fn goals_stopped_with_the_lease_resume_once_and_a_restart_offers_nothing() {
    let mut r = Rig::load("recovery_lease_lost", 0.0);
    assert!(r.draw().contains(ko(T::Interrupted)));
    r.enter();
    r.enter();
    r.idle();
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].params,
        P::RecoveryResume {
            goal_ids: vec!["G3".into()]
        }
    );
    assert!(sent[0].item_id.is_none() && sent[0].target.is_none());
    assert_eq!(r.state().engine.state, EngineState::Running);

    let mut r = Rig::load("recovery_restart", 0.0);
    let shown = r.draw();
    assert!(shown.contains(ko(T::Resumed)) && !shown.contains(ko(T::Interrupted)));
}

#[test]
fn a_decision_the_engine_does_not_run_is_shown_without_a_request() {
    let mut data = scenario("home_running");
    let rows = data["snapshot"]["todo"]["decide_now"].as_array_mut();
    for row in rows.unwrap() {
        if row["kind"] == "package_request" {
            row["actions"][0]["params"] = json!([]);
        }
    }
    let mut r = Rig::start(&data, 0.0, OPERATE);
    let rows = r.state().todo.decide_now.len();
    for _ in 0..rows {
        if r.draw().contains(ko(T::Unsupported)) {
            break;
        }
        r.press(KeyCode::Down);
    }
    r.settle();
    assert!(r.draw().contains(ko(T::Unsupported)));
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::Unsupported));

    // Only the choice that this page cannot do stands behind the key.
    let mut data = scenario("hold_blocked");
    data["queries"]["diagnosis"]["actions"]
        .as_array_mut()
        .unwrap()
        .retain(|a| a["key"] != "3" || a["action"] == "hold_skip_card");
    let actions = data["queries"]["diagnosis"]["actions"].as_array_mut();
    let mut skip = actions.unwrap().iter_mut().filter(|a| a["key"] == "3");
    skip.next().unwrap()["action"] = json!("hold_retry_group");
    let mut r = Rig::start(&data, 16.0, OPERATE);
    r.diagnose();
    r.key('3');
    assert_eq!(r.screen.notice(), Some(T::Unsupported));
    assert!(r.sent().is_empty());
}

#[test]
fn work_that_goes_on_does_not_take_a_key_away() {
    let mut data = scenario("home_running");
    data["responses"] = json!([{
        "match": {"action": "pause"},
        "response": {"request_id": "", "status": "done"}
    }]);
    let mut r = Rig::start(&data, 0.0, OPERATE);
    // Activity of three cards arrives behind the drawn page.
    r.advance(5.0);
    thread::sleep(Duration::from_millis(600));
    r.key('p');
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::Pause]);
}

#[test]
fn worker_text_is_labelled_and_cannot_control_the_terminal() {
    let mut data = scenario("hold_blocked");
    data["queries"]["diagnosis"]["log_tail"][0]["text"] =
        json!("\u{1b}[2JFAILED\u{202e} here\u{7}");
    let mut r = Rig::start(&data, 16.0, OPERATE);
    r.diagnose();
    r.press(KeyCode::End);
    let shown = r.draw();
    assert!(shown.contains("FAILED here"), "{shown}");
    assert!(!shown.contains(['\u{1b}', '\u{202e}', '\u{7}']));
}

#[test]
fn a_held_key_never_answers_what_it_opened() {
    let mut r = Rig::load("hold_blocked", 16.0);
    for _ in 0..30 {
        r.enter();
        assert!(!r.event(KeyEvent::new_with_kind(
            KeyCode::Char('3'),
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        )));
        r.now += Duration::from_millis(40);
        r.draw();
    }
    r.settle();
    assert!(r.sent().is_empty());
}

#[test]
fn a_hint_that_is_too_long_or_about_an_older_hold_is_not_sent() {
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
    let mut r = Rig::start(&data, 16.0, OPERATE);
    r.diagnose();
    r.key('1');
    assert!(!r.screen.handle(Event::Paste("가".repeat(2001)), r.now));
    r.settle();
    r.enter();
    assert!(r.sent().is_empty());
    assert_eq!(r.screen.notice(), Some(T::TooLong));
    r.advance(20.0);
    r.until("the dropped text", |r| {
        r.screen.notice() == Some(T::DraftDropped)
    });
    r.settle();
    r.settle();
    assert!(r.sent().is_empty());
}

fn write(r: &mut Rig, text: &str) {
    for c in text.chars() {
        r.key(c);
    }
    r.settle();
}

#[test]
fn feedback_about_the_goal_leaves_once_and_its_fate_is_shown() {
    for (name, end) in [("feedback_applied", "C00016"), ("feedback_archived", "F13")] {
        let mut r = Rig::load(name, 0.0);
        r.key('ㄹ');
        write(&mut r, "평점 색을 바꿔 줘");
        assert!(r.sent().is_empty(), "typing sent something");
        for _ in 0..5 {
            r.enter();
        }
        r.idle();
        r.until_shown(end);
        let sent = r.sent();
        assert_eq!(sent.len(), 1, "{name}");
        assert_eq!(
            sent[0].params,
            P::FeedbackSubmit {
                goal_id: "G1".into(),
                text: "평점 색을 바꿔 줘".into()
            }
        );
        // The engine refuses feedback that names a row.
        assert!(sent[0].item_id.is_none() && sent[0].expect.item_version.is_none());
        assert_eq!(sent[0].target.as_ref().map(|t| t.id.as_str()), Some("G1"));
        assert!(!r.draw().contains("평점 색을 바꿔 줘"));
    }
}

#[test]
fn feedback_being_typed_survives_a_new_row() {
    let mut data = scenario("hold_blocked");
    let mut newer = data["script"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["event"]["kind"] == "todo_upsert")
        .unwrap()
        .clone();
    newer["after_s"] = json!(30.0);
    newer["event"]["item"]["version"] = json!(2);
    data["script"].as_array_mut().unwrap().push(newer);
    let mut r = Rig::start(&data, 16.0, OPERATE);
    r.key('f');
    write(&mut r, "keep me");
    r.advance(20.0);
    r.until("the new row", |r| r.state().todo.decide_now[0].version == 2);
    thread::sleep(Duration::from_millis(600));
    r.until_shown("keep me");
    r.settle();
    r.enter();
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::FeedbackSubmit]);
}

#[test]
fn refused_or_lost_feedback_is_not_sent_again() {
    let mut data = scenario("feedback_applied");
    data["responses"] = json!([]);
    let mut r = Rig::start(&data, 0.0, OPERATE);
    r.key('f');
    write(&mut r, "refused");
    r.enter();
    r.idle();
    assert_eq!(r.screen.notice(), Some(T::Rejected));
    assert!(r.draw().contains("refused"), "the text was thrown away");
    assert_eq!(r.sent().len(), 1);

    let mut r = Rig::load("feedback_applied", 0.0);
    r.key('f');
    write(&mut r, "lost");
    r.wire.lose_answer.store(true, SeqCst);
    r.enter();
    r.until("loss", |r| !r.screen.connected());
    assert_eq!(r.screen.notice(), Some(T::Unknown));
    r.wire.down.store(false, SeqCst);
    r.until("reconnection", |r| r.screen.connected());
    r.settle();
    r.settle();
    assert_eq!(r.sent().len(), 1);

    let mut r = Rig::start(&scenario("feedback_applied"), 0.0, READ_ONLY);
    r.key('f');
    write(&mut r, "no rights");
    r.enter();
    r.settle();
    assert!(r.sent().is_empty());
}

#[test]
fn the_m1_preview_shows_its_proof_first_and_runs_nothing() {
    // The engine marks the goal but adds no row yet: both ways lead to the same page.
    for bare in [false, true] {
        let mut data = scenario("m1_preview_web");
        if bare {
            let script = data["script"].as_array_mut().unwrap();
            script.retain(|s| s["event"]["kind"] != "todo_upsert");
        }
        let mut r = Rig::start(&data, 26.0, OPERATE);
        let list = r.draw();
        assert!(list.contains(ko(T::Fyi)) && list.contains(ko(T::NothingToDecide)));
        r.enter();
        r.until_shown(ko(T::ProofFrom));
        let page = r.draw();
        assert!(page.contains("/api/places") && page.contains(ko(T::ProofNotRun)));
        assert!(page.contains(ko(T::Unexercised)));
        let proof = page.find("/api/places");
        let run = page.find("npm run dev");
        assert!(bare == run.is_none() && (bare || proof < run), "{page}");
        r.press(KeyCode::Esc);
        assert!(r.draw().contains(ko(T::DecideNow)));
        assert!(r.sent().is_empty());
    }
}

#[test]
fn a_proof_and_the_changes_open_from_the_preview() {
    let mut r = Rig::load("m1_preview_web", 26.0);
    r.enter();
    r.until_shown(ko(T::ProofFrom));
    // The third proof is the answer of the API, whose text is longer than its line.
    assert!(!r.draw().contains("골목 국수"));
    r.press(KeyCode::Down);
    r.press(KeyCode::Down);
    r.settle();
    r.enter();
    r.until_shown("골목 국수");
    assert!(r.draw().contains(ko(T::FullText)));
    r.press(KeyCode::Esc);
    r.until_shown(ko(T::ProofFrom));

    // `d` reads the changes, one level at a time.
    r.settle();
    r.key('d');
    r.until_shown("src/MapView.tsx");
    r.press(KeyCode::Esc);
    r.until_shown(ko(T::ProofFrom));
    r.press(KeyCode::Esc);
    // The row of the list has the same key.
    r.settle();
    r.key('d');
    r.until_shown("src/MapView.tsx");
    r.press(KeyCode::Esc);
    assert!(r.draw().contains(ko(T::DecideNow)));
    assert!(r.sent().is_empty());
}

#[test]
fn a_proof_of_another_commit_or_milestone_is_not_shown() {
    for (pointer, value) in [
        ("/queries/proof/milestone", json!("M2")),
        ("/queries/proof/goal_id", json!("G2")),
        ("/queries/proof/artifacts/0/sha", json!("0000000")),
    ] {
        let mut data = scenario("m1_preview_web");
        *data.pointer_mut(pointer).unwrap() = value;
        let mut r = Rig::start(&data, 26.0, OPERATE);
        r.enter();
        r.until_shown(ko(T::ProofUnread));
        assert!(!r.draw().contains("/api/places"));
    }
}

#[test]
fn a_failed_proof_shows_which_check_failed_before_it_is_answered() {
    let mut r = Rig::load("s4_proof_failed", 21.0);
    r.key('d');
    r.until_shown(ko(T::ProofFrom));
    assert!(r.draw().contains(ko(T::ProofFail)));
    // The keys of the row do nothing on the page of its proof, but a proof opens in full.
    r.settle();
    r.key('r');
    r.key('d');
    r.press(KeyCode::Down);
    r.settle();
    r.enter();
    r.until_shown(ko(T::FullText));
    assert!(r.sent().is_empty());
}

#[test]
fn a_note_is_put_away_once_with_the_version_that_was_read() {
    let mut r = Rig::load("package_auto_logged", 9.0);
    assert!(r.draw().contains(ko(T::Fyi)) && r.draw().contains("dtype_backend"));
    let version = r.state().todo.fyi[0].version;
    r.key('x');
    r.key('x');
    r.idle();
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].params,
        P::TodoDismiss {
            item_id: "package_auto_installed:D7".into()
        }
    );
    bound(&sent[0], "package_auto_installed:D7", version);
    assert!(r.state().todo.fyi.is_empty());
}

#[test]
fn a_note_that_changed_after_it_was_drawn_is_not_put_away() {
    let mut data = scenario("package_auto_logged");
    let script = data["script"].as_array_mut().unwrap();
    script.retain(|s| s["after_s"].as_f64().unwrap() < 10.0);
    let mut newer = script
        .iter()
        .find(|s| s["event"]["kind"] == "todo_upsert")
        .unwrap()
        .clone();
    newer["after_s"] = json!(30.0);
    newer["event"]["item"]["version"] = json!(2);
    script.push(newer);
    let mut r = Rig::start(&data, 9.0, OPERATE);
    r.advance(25.0);
    // The link has the new row before the screen draws it.
    thread::sleep(Duration::from_millis(600));
    r.key('x');
    assert_eq!(r.screen.notice(), Some(T::Changed));
    r.draw();
    r.key('x');
    assert!(r.sent().is_empty(), "a row nobody could read was put away");
    r.settle();
    r.settle();
    r.key('x');
    r.idle();
    bound(&r.sent()[0], "package_auto_installed:D7", 2);
}

#[test]
fn the_run_command_is_copied_as_shown_and_never_run() {
    let mut r = Rig::load("m1_preview_web", 26.0);
    let copied = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&copied);
    r.screen.set_copier(move |text| {
        sink.lock().unwrap().push(text.to_owned());
        CopyRoute::Osc52
    });
    r.key('c');
    r.enter();
    r.until_shown(ko(T::RunIt));
    r.settle();
    r.key('ㅊ');
    let command = "cd /work/orch-state/previews/G1 && npm run dev";
    assert_eq!(*copied.lock().unwrap(), [command, command]);
    assert!(r.draw().contains(command));
    assert!(r.sent().is_empty());
}

#[test]
fn a_command_that_hides_something_is_not_copied() {
    let mut data = scenario("m1_preview_web");
    for step in data["script"].as_array_mut().unwrap() {
        if let Some(copy) = step["event"].pointer_mut("/item/actions/1/copy") {
            copy["display"] = json!("npm run dev\u{202e}\n rm");
        }
    }
    let mut r = Rig::start(&data, 26.0, OPERATE);
    let copied = Arc::new(Mutex::new(0));
    let sink = Arc::clone(&copied);
    r.screen.set_copier(move |_| {
        *sink.lock().unwrap() += 1;
        CopyRoute::Osc52
    });
    r.key('c');
    assert_eq!(r.screen.notice(), Some(T::Unsupported));
    assert_eq!(*copied.lock().unwrap(), 0);
}
