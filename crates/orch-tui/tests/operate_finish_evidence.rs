//! What the completion briefing says about its evidence (DESIGN.md §25.6): each proof has one
//! state, and what the engine did not give is never shown as a pass, a zero or "none".
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use orch_client::{ClientError, EngineClient};
use orch_contract::{ActionKind, ActionRequest, ActionResponse, Locale, Snapshot, UxEvent};
use orch_mock::{MockEngine, scenario_dir};
use orch_tui::{
    i18n::ScreenText as T,
    link::{EngineLink, LinkAccess},
    maedeup::operate::Operate,
};
use ratatui::{Terminal, backend::TestBackend};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(8);
/// Every script here ends with the briefing within this time.
const FINISHED: f64 = 35.0;
const STATES: [T; 5] = [
    T::ProofPass,
    T::ProofFail,
    T::ProofNotRun,
    T::ProofFlaky,
    T::ProofUnverified,
];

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
    size: (u16, u16),
}

fn ko(text: T) -> &'static str {
    text.text(Locale::Ko)
}

fn scenario(name: &str) -> Value {
    let path = scenario_dir().join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// The page of a finished goal whose briefing was changed first.
fn briefed(name: &str, change: impl FnOnce(&mut Value)) -> Rig {
    let mut data = scenario(name);
    change(&mut data["queries"]["briefing"]);
    let mut mock = MockEngine::from_json(&data.to_string()).unwrap();
    mock.advance(FINISHED).unwrap();
    let mock = Arc::new(Mutex::new(mock));
    let (shared, now) = (Arc::clone(&mock), Instant::now());
    let screen = Operate::new(
        move || {
            let mut link = EngineLink::new(Client(Arc::clone(&shared)))
                .with_access(|_| LinkAccess::Operate { leased: false });
            link.connect()?;
            link.watch_foreground(|_| Ok(()))
        },
        now,
    );
    let mut rig = Rig {
        screen,
        mock,
        now,
        size: (110, 70),
    };
    rig.until(|r, _| r.screen.connected());
    rig.settle();
    rig.press(KeyCode::Char('g'));
    rig.until(|_, shown| shown.contains(ko(T::Results)) || shown.contains(ko(T::BriefFailed)));
    rig.settle();
    rig
}

impl Rig {
    fn draw(&mut self) -> String {
        self.screen.update(self.now);
        let (width, height) = self.size;
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let done = terminal
            .draw(|f| f.render_widget(&self.screen, f.area()))
            .unwrap();
        let mut text = String::new();
        for y in 0..height {
            let mut x = 0;
            while x < width {
                let symbol = done.buffer[(x, y)].symbol();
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

    fn until(&mut self, done: impl Fn(&Self, &str) -> bool) {
        let end = Instant::now() + LIMIT;
        loop {
            let shown = self.draw();
            if done(self, &shown) {
                return;
            }
            assert!(Instant::now() < end, "{shown}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn press(&mut self, code: KeyCode) {
        let key = KeyEvent::new(code, KeyModifiers::NONE);
        assert!(!self.screen.handle(Event::Key(key), self.now));
    }

    fn kinds(&self) -> Vec<ActionKind> {
        let mock = self.mock.lock().unwrap();
        mock.requests().iter().map(ActionRequest::action).collect()
    }
}

/// The lines under a heading, up to the next blank one.
fn section(shown: &str, title: T) -> String {
    let lines = shown.lines().skip_while(|line| line.trim() != ko(title));
    let body: Vec<_> = lines
        .skip(1)
        .take_while(|line| !line.trim().is_empty())
        .collect();
    assert!(!body.is_empty(), "no {}:\n{shown}", ko(title));
    body.join("\n")
}

fn fact(shown: &str, name: T) -> String {
    let head = format!("  {}  ", ko(name));
    let line = shown.lines().find(|line| line.contains(&head));
    let line = line.unwrap_or_else(|| panic!("no {}:\n{shown}", ko(name)));
    line.split(&head).nth(1).unwrap().trim().to_owned()
}

#[test]
fn each_proof_shows_exactly_one_state() {
    for (status, flaky, state) in [
        ("pass", false, T::ProofPass),
        ("fail", false, T::ProofFail),
        ("skipped", false, T::ProofNotRun),
        ("pass", true, T::ProofFlaky),
        ("fail", true, T::ProofFlaky),
    ] {
        for required in [true, false] {
            let mut r = briefed("s5_web", |b| {
                let all = b["proof"]["artifacts"].as_array_mut().unwrap();
                all.truncate(1);
                all[0]["status"] = json!(status);
                all[0]["flaky"] = json!(flaky);
                all[0]["required"] = json!(required);
            });
            let shown = r.draw();
            let row = shown.lines().find(|line| line.contains('▸')).unwrap();
            let words = row.rsplit("  · ").next().unwrap();
            let named: Vec<_> = STATES.iter().filter(|s| words.contains(ko(**s))).collect();
            assert_eq!(named, [&state], "{status} {flaky}: {row}");
            assert_eq!(words.contains(ko(T::ProofRequired)), required, "{row}");
            assert_eq!(row.contains('✓'), state == T::ProofPass, "{row}");
        }
    }
}

#[test]
fn what_the_engine_leaves_empty_is_not_called_none() {
    // The engine fills these in for no finished goal yet.
    let mut r = briefed("s5_web", |b| {
        for list in ["outputs", "one_way", "amendments", "lessons", "idle_rules"] {
            b[list] = json!([]);
        }
        for none in ["proof", "trusted_base"] {
            b[none] = Value::Null;
        }
        b["stats"]["models"] = json!([]);
        b["stats"]["limits"] = json!([]);
        b["stats"]["duration_s"] = json!(45);
        b["verify_share"] = json!({"target": 0.55, "actual": null});
    });
    let shown = r.draw();
    for title in [T::OneWayChanges, T::TrustedBase] {
        assert_eq!(section(&shown, title).trim(), ko(T::NotGiven));
    }
    for name in [T::ModelsUsed, T::LimitUse, T::TryIt] {
        assert_eq!(fact(&shown, name), ko(T::NotGiven));
    }
    assert_eq!(section(&shown, T::Proofs).trim(), ko(T::NoProof));
    // The target is the engine's, whatever it is, and an unknown share has no number.
    let share = fact(&shown, T::VerifyShare);
    assert!(share.contains("55%") && share.contains(ko(T::NotKnown)));
    assert_eq!(share.matches('%').count(), 1, "{share}");
    assert!(!shown.contains("70%") && !shown.contains('✓'), "{shown}");
    assert!(section(&shown, T::Results).contains("<1 "), "{shown}");
}

#[test]
fn the_checks_the_engine_ran_have_names() {
    // What the engine sends for a finished goal, and an id that only a design gives.
    let mut r = briefed("s5_web", |b| {
        b["trusted_base"]["checks"] = json!([
            "nonexec",
            "lint",
            "typecheck",
            "red_check",
            "acceptance",
            "full_test",
            "own_check"
        ]);
    });
    let checks = [
        T::ChangedFiles,
        T::CheckLint,
        T::CheckTypes,
        T::FailsFirst,
        T::PinnedTests,
        T::WholeTest,
    ]
    .map(ko);
    let shown = r.draw();
    assert_eq!(
        fact(&shown, T::Checks),
        format!("{}, own_check", checks.join(", "))
    );
}

#[test]
fn empty_parts_of_the_trusted_base_are_not_called_none() {
    let mut r = briefed("s5_web", |b| {
        b["trusted_base"]["checks"] = json!([]);
        b["trusted_base"]["judge_vendors"] = json!([]);
        b["stats"]["limits"][0]["used_pct_delta"] = Value::Null;
    });
    let shown = r.draw();
    assert_eq!(fact(&shown, T::Checks), ko(T::NotGiven));
    assert_eq!(fact(&shown, T::Judges), ko(T::NotGiven));
    assert!(fact(&shown, T::LimitUse).contains(ko(T::NotKnown)));
}

#[test]
fn an_output_that_failed_its_check_or_had_none_says_so() {
    for (ok, state) in [
        (json!(true), T::ProofPass),
        (json!(false), T::ProofFail),
        (Value::Null, T::ProofUnverified),
    ] {
        let mut r = briefed("s5_web", |b| {
            b["outputs"] = scenario("s5_ml")["queries"]["briefing"]["outputs"].clone();
            b["outputs"][0]["submission_path"] = json!("out/submission.csv");
            b["outputs"][0]["submission_ok"] = ok.clone();
            let row = json!({"path": "out/report.pdf", "bytes": 10, "check_ok": ok});
            let generic = json!({"kind": "generic", "artifacts": [row]});
            b["outputs"].as_array_mut().unwrap().push(generic);
        });
        let shown = r.draw();
        let rows: Vec<_> = shown
            .lines()
            .filter(|line| line.contains(ko(T::TryIt)))
            .collect();
        assert_eq!(rows.len(), 2, "{shown}");
        for row in rows {
            assert!(row.trim_end().ends_with(ko(state)), "{ok}: {row}");
        }
    }
    // A failed check stays visible without the name of the file.
    let mut r = briefed("s5_web", |b| {
        b["outputs"] = scenario("s5_ml")["queries"]["briefing"]["outputs"].clone();
        b["outputs"][0]["submission_path"] = Value::Null;
        b["outputs"][0]["submission_ok"] = json!(false);
    });
    assert!(fact(&r.draw(), T::TryIt).ends_with(ko(T::ProofFail)));
}

/// An older or newer engine: the contract asks for every key, and knows three states.
#[test]
fn a_briefing_that_cannot_be_read_whole_shows_no_result() {
    let faults: [fn(&mut Value); 4] = [
        |b| drop(b.as_object_mut().unwrap().remove("trusted_base")),
        |b| drop(b.as_object_mut().unwrap().remove("one_way")),
        |b| drop(b["verify_share"].as_object_mut().unwrap().remove("actual")),
        |b| b["proof"]["artifacts"][0]["status"] = json!("ok"),
    ];
    for (n, fault) in faults.into_iter().enumerate() {
        let mut r = briefed("s5_web", fault);
        let shown = r.draw();
        assert!(shown.contains(ko(T::BriefFailed)), "{n}:\n{shown}");
        assert!(!shown.contains('✓') && !shown.contains(ko(T::Results)));
        for key in ['x', '2', '3', '4', '5'] {
            r.press(KeyCode::Char(key));
            r.settle();
        }
        assert!(r.kinds().is_empty(), "{n}");
    }
}

#[test]
fn a_narrow_screen_shows_the_same_states_in_the_same_order() {
    let mut r = briefed("s5_trusted_base", |b| b["stats"]["models"] = json!([]));
    r.size = (60, 24);
    r.settle();
    // Read to the end. Wrapping may break a word, so compare without spaces.
    let squeeze = |s: &str| s.split_whitespace().collect::<String>();
    let mut read = Vec::new();
    for _ in 0..12 {
        let page = r.draw();
        read.extend(page.lines().map(squeeze).filter(|l| !l.is_empty()));
        r.press(KeyCode::PageDown);
    }
    let text = read.concat();
    for state in [T::ProofPass, T::ProofFlaky, T::ProofNotRun, T::NotGiven] {
        assert!(text.contains(&squeeze(ko(state))), "{}", ko(state));
    }
    let at = |t: T| read.iter().position(|line| *line == squeeze(ko(t)));
    let order = [T::Proofs, T::OneWayChanges, T::Results, T::TrustedBase].map(at);
    assert!(order[0].is_some() && order.is_sorted(), "{order:?}");
}

#[test]
fn missing_evidence_does_not_loosen_the_confirmation_of_a_landing() {
    let mut r = briefed("s5_landing_branch", |b| {
        b["proof"] = Value::Null;
        b["one_way"] = json!([]);
    });
    r.press(KeyCode::Char('2'));
    r.until(|_, shown| shown.contains(ko(T::PickLanding)));
    let end = Instant::now() + LIMIT;
    while r.kinds().is_empty() {
        assert!(Instant::now() < end);
        r.settle();
        r.press(KeyCode::Char('1'));
        thread::sleep(Duration::from_millis(2));
    }
    r.until(|_, shown| shown.contains(ko(T::KeysDialog)));
    r.settle();
    assert_eq!(
        r.kinds(),
        [ActionKind::LandingApply],
        "nothing confirmed yet"
    );
    r.press(KeyCode::Enter);
    r.until(|r, _| r.kinds().len() == 2);
    r.settle();
    assert_eq!(r.kinds(), [ActionKind::LandingApply, ActionKind::Confirm]);
}
