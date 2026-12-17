//! The same keystroke can be a navigation alias or text, depending on focus.
use orch_client::{ClientError, EngineClient};
use orch_contract::{ActionRequest, ActionResponse, Snapshot, UxEvent};
use orch_mock::MockEngine;
use orch_tui::input::{Focus, HomeInput, KeyAction};
use orch_tui::interaction::editor::MAX_BYTES;
use orch_tui::link::{EngineLink, LinkAccess, LinkError};
use serde_json::{Value, json};

struct Client {
    mock: MockEngine,
    calls: Vec<Value>,
    answer: Value,
    incompatible: bool,
}

impl EngineClient for Client {
    fn hello(&mut self) -> Result<String, ClientError> {
        if self.incompatible {
            return Ok("999.0".into());
        }
        self.mock.hello()
    }
    fn snapshot(&mut self) -> Result<Snapshot, ClientError> {
        self.mock.snapshot()
    }
    fn events(&mut self, seq: i64) -> Result<Vec<UxEvent>, ClientError> {
        self.mock.events(seq)
    }
    fn act(&mut self, _: &ActionRequest) -> Result<ActionResponse, ClientError> {
        panic!("completion cannot submit a command")
    }
    fn query(&mut self, name: &str, args: &Value) -> Result<Value, ClientError> {
        assert_eq!(name, "autocomplete");
        self.calls.push(args.clone());
        Ok(self.answer.clone())
    }
}

fn connected(answer: Value) -> EngineLink<Client> {
    let mock = MockEngine::load("home_quota_levels").unwrap();
    let mut link = EngineLink::new(Client {
        mock,
        calls: vec![],
        answer,
        incompatible: false,
    });
    link.connect().unwrap();
    link
}

fn candidate(source: &str, text: &str) -> Value {
    let label = match source {
        "hold" | "goal" | "todo" | "wordtable" | "recent" => format!("autocomplete.{source}"),
        _ => "autocomplete.todo".to_owned(),
    };
    json!({"source":source,"text":text,"label":{"key":label}})
}

#[test]
fn all_dubeolsik_aliases_are_navigation_only_and_the_hint_fires_once() {
    let mut home = HomeInput::default();
    assert!(!home.take_alias_hint());
    for (index, (jamo, latin)) in "ㅂㅈㄷㄱㅅㅛㅕㅑㅐㅔㅁㄴㅇㄹㅎㅗㅓㅏㅣㅋㅌㅊㅍㅠㅜㅡ"
        .chars()
        .zip("qwertyuiopasdfghjklzxcvbnm".chars())
        .enumerate()
    {
        assert_eq!(home.character(jamo), HomeInput::default().character(latin));
        assert_eq!(home.take_alias_hint(), index == 0);
        assert!(!home.take_alias_hint());
        home.leave_input();
    }
    for key in ['ㅃ', 'ㅒ', '가'] {
        assert_eq!(home.character(key), KeyAction::Ignore);
    }
    assert_eq!(home.character('ㅑ'), KeyAction::Focus(Focus::Input));
    for key in "ㅂㅑㅈㅎ한글qiw/x".chars() {
        assert_eq!(home.character(key), KeyAction::Insert(key));
    }
    assert_eq!(home.character('\n'), KeyAction::Ignore);
    assert_eq!(home.character('!'), KeyAction::StopAll);
    assert!(home.leave_input());
    assert!(!home.leave_input());
}

#[test]
fn tab_cycles_and_escape_returns_to_the_previous_pane() {
    let link = connected(json!([]));
    let mut home = HomeInput::default();
    assert_eq!(home.focus(), Focus::Todo);
    for focus in [Focus::Cards, Focus::LivePeek, Focus::Input, Focus::Todo] {
        assert_eq!(home.tab(&link, "", None), None);
        assert_eq!(home.focus(), focus);
    }
    home.tab(&link, "", None);
    assert_eq!(home.character('/'), KeyAction::Focus(Focus::Input));
    assert!(home.leave_input());
    assert_eq!(home.focus(), Focus::Cards);
}

#[test]
fn only_the_requested_prefix_on_the_current_stream_can_fill_input() {
    let mut link = connected(json!([
        candidate("goal", "목표 G1"),
        candidate("hold", "목표 C00001")
    ]));
    let list = link.autocomplete("목표").unwrap();
    assert_eq!(link.client_mut().calls, vec![json!({"prefix":"목표"})]);
    let selected = Some((&list, 1));
    let mut home = HomeInput::default();
    assert_eq!(home.tab(&link, "목표", selected), None);
    assert_eq!(home.focus(), Focus::Cards);
    home.character('i');
    assert_eq!(
        home.completion(&link, "목표", selected),
        Some("목표 C00001")
    );
    assert_eq!(home.tab(&link, "목표", selected), Some("목표 C00001"));
    assert_eq!(home.focus(), Focus::Input);
    assert_eq!(home.completion(&link, "목표", Some((&list, 2))), None);
    assert!(link.candidates(&list, "목표 G").is_empty());
    assert_eq!(home.tab(&link, "목표 G", selected), None);
    assert_eq!(home.focus(), Focus::Todo);
    link.connect().unwrap();
    home.character('/');
    assert_eq!(home.tab(&link, "목표", selected), None);
    assert_eq!(home.focus(), Focus::Todo);
}

#[test]
fn only_safe_structured_prefix_extensions_are_offered() {
    let mut rows: Vec<_> = ["hold", "goal", "todo", "wordtable", "recent"]
        .iter()
        .map(|s| candidate(s, &format!("go {s}")))
        .collect();
    for source in ["worker", "model", "external", "unknown"] {
        rows.push(candidate(source, "go stop"));
    }
    for text in [
        "go",
        "other",
        "go\n!",
        "go\u{1b}[m",
        "go\u{202e}abc",
        "go\u{200b}!",
        "go\u{0085}",
        "go\u{e0061}",
        "go password=value",
    ] {
        rows.push(candidate("todo", text));
    }
    let mut worker = candidate("todo", "go G2");
    worker["label"]["text_args"] =
        json!({"name":{"text":"other","origin":"worker","tainted":true}});
    rows.push(worker);
    let mut wrong_key = candidate("goal", "go wrong");
    wrong_key["label"]["key"] = json!("autocomplete.recent");
    rows.push(wrong_key);
    let mut extra = candidate("hold", "go extra");
    extra["label"]["args"] = json!({"card": "G2"});
    rows.push(extra);
    let mut link = connected(json!(rows));
    let list = link.autocomplete("go").unwrap();
    let items = link.candidates(&list, "go");
    assert_eq!(
        items.iter().map(|c| c.source.as_str()).collect::<Vec<_>>(),
        ["hold", "goal", "todo", "wordtable", "recent"]
    );
}

#[test]
fn the_menu_and_ghost_share_the_same_korean_grapheme_boundary() {
    let mut link = connected(json!([candidate("goal", "목표 G1")]));
    let list = link.autocomplete("목").unwrap();
    assert_eq!(link.client_mut().calls, [json!({"prefix":"목"})]);
    let frame = link.input_frame(Some(&list));
    for prefix in ["목", "목"] {
        assert_eq!(link.candidates(&list, prefix).len(), 1);
        assert_eq!(frame.candidates(prefix)[0].text, "목표 G1");
        assert_eq!(frame.suffix(prefix, 0), Some("표 G1"));
        assert_eq!(frame.suffix(prefix, 1), None);
    }
    assert_eq!(frame.suffix("모", 0), None);
    let partial = link.autocomplete("모").unwrap();
    assert!(link.candidates(&partial, "모").is_empty());
}

#[test]
fn unsafe_or_oversized_queries_never_reach_the_client() {
    let mut link = connected(json!([]));
    for prefix in [
        "Bearer ",
        "sk-proj-",
        "글\t자",
        "목\u{202e}표",
        &"a".repeat(MAX_BYTES + 1),
    ] {
        assert!(matches!(
            link.autocomplete(prefix),
            Err(LinkError::InvalidAction)
        ));
    }
    assert!(link.client_mut().calls.is_empty());
    assert!(link.writable());
}

#[test]
fn a_downgrade_during_the_query_retires_the_answer_and_the_old_grant() {
    let mut link = connected(json!([candidate("goal", "목표 G1")])).with_access(|client| {
        if client.calls.is_empty() {
            LinkAccess::Operate { leased: true }
        } else {
            LinkAccess::ReadOnly
        }
    });
    let frame = link.input_frame(None);
    assert!(frame.writable());
    assert!(matches!(link.autocomplete("목"), Err(LinkError::ReadOnly)));
    assert!(!frame.writable());
    assert!(!frame.can_stop());
    assert!(link.snapshot().is_some());
    link.client_mut().calls.clear();
    assert!(link.input_frame(None).writable());
    assert!(!frame.writable());
}

#[test]
fn a_view_only_handshake_retires_suggestions_and_sends_no_draft() {
    let mut link = connected(json!([candidate("goal", "목표 G1")]));
    let list = link.autocomplete("목").unwrap();
    link.client_mut().incompatible = true;
    link.connect().unwrap();
    let frame = link.input_frame(Some(&list));
    assert!(!frame.writable());
    assert!(frame.candidates("목").is_empty());
    assert!(matches!(
        link.autocomplete("초안"),
        Err(LinkError::ReadOnly)
    ));
    assert_eq!(link.client_mut().calls, [json!({"prefix":"목"})]);
}

#[test]
fn multiline_input_is_never_queried_and_a_malformed_answer_retires_old_results() {
    let mut link = connected(json!([candidate("goal", "goal")]));
    assert!(matches!(
        link.autocomplete("g\n!"),
        Err(LinkError::InvalidAction)
    ));
    assert!(link.client_mut().calls.is_empty());
    let list = link.autocomplete("g").unwrap();
    link.client_mut().answer = json!([{"text":"goal"}]);
    assert!(matches!(link.autocomplete("g"), Err(LinkError::Protocol)));
    assert!(link.candidates(&list, "g").is_empty());
    assert!(matches!(link.autocomplete("g"), Err(LinkError::Offline)));
}
