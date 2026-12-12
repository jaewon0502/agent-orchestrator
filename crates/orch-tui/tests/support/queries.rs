//! Capture request arguments that the official scenario engine does not inspect.
use orch_client::{ClientError, EngineClient};
use orch_contract::{ActionRequest, ActionResponse, Snapshot, UxEvent};
use orch_mock::MockEngine;
use orch_tui::link::EngineLink;
use serde_json::Value;

pub struct Recorder {
    mock: MockEngine,
    pub sent: Vec<(String, Value)>,
}

pub fn record(mock: MockEngine) -> EngineLink<Recorder> {
    let mut link = EngineLink::new(Recorder {
        mock,
        sent: Vec::new(),
    });
    link.connect().unwrap();
    link
}

impl EngineClient for Recorder {
    fn hello(&mut self) -> Result<String, ClientError> {
        self.mock.hello()
    }
    fn snapshot(&mut self) -> Result<Snapshot, ClientError> {
        self.mock.snapshot()
    }
    fn events(&mut self, seq: i64) -> Result<Vec<UxEvent>, ClientError> {
        self.mock.events(seq)
    }
    fn act(&mut self, _: &ActionRequest) -> Result<ActionResponse, ClientError> {
        panic!("a read-only query must never submit an action")
    }
    fn query(&mut self, name: &str, args: &Value) -> Result<Value, ClientError> {
        self.sent.push((name.into(), args.clone()));
        self.mock.query(name, args)
    }
}
