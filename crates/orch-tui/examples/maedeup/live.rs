//! Snapshot polling is isolated from drawing and input. No command, lease,
//! discovery or registration is sent to the daemon.
use orch_client::{ClientError, same_major};
use orch_contract::{CONTRACT_VERSION, Locale, Snapshot};
use orch_tui::i18n;
use orch_tui::maedeup::{
    Maedeup,
    metrics::{AgentMemory, AttemptMap},
};
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant},
};

const INTERVAL: Duration = Duration::from_secs(2);
const INVALID: &str = "응답 형식 오류 · 다시 연결 중";
const DISCONNECTED: &str = "연결 끊김 · 다시 연결 중";
const BUSY: &str = "엔진이 바쁩니다 · 다시 연결 중";
const TOO_LARGE: &str = "상태 정보가 너무 큽니다";
const INTERNAL: &str = "엔진 내부 오류 · 다시 연결 중";
const MAP_ERROR: &str = "작업자 연결 정보 확인 필요";
const LATE: &str = "상태 갱신 지연 · 다시 연결 중";

pub struct Observer {
    path: PathBuf,
    registry: Option<PathBuf>,
    attempts: AttemptMap,
    locale: Locale,
    cursor: Option<(String, i64)>,
}

pub struct Frame {
    state: Option<Snapshot>,
    memory: Option<Vec<AgentMemory>>,
    notice: Option<&'static str>,
    at: Instant,
}

impl Frame {
    fn unavailable(note: &'static str, managed: bool) -> Self {
        Self {
            state: None,
            memory: managed.then(Vec::new),
            notice: Some(note),
            at: Instant::now(),
        }
    }

    pub fn apply(self, ui: &mut Maedeup) {
        ui.refresh(self.state.as_ref());
        if let Some(rows) = self.memory {
            ui.set_local_memory(rows);
        }
        ui.set_connection_notice(self.notice);
    }
}

fn registry(path: &Path) -> Option<String> {
    const LIMIT: u64 = 64 * 1024;
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > LIMIT {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(LIMIT + 1).read_to_string(&mut text).ok()?;
    (text.len() <= LIMIT as usize).then_some(text)
}

impl Observer {
    pub fn new(path: PathBuf, registry: Option<PathBuf>) -> Self {
        Self {
            path,
            registry,
            attempts: AttemptMap::default(),
            locale: Locale::Ko,
            cursor: None,
        }
    }

    pub fn sample(&mut self) -> Frame {
        #[cfg(unix)]
        let result = orch_client::read_snapshot(&self.path);
        #[cfg(not(unix))]
        let result = Err(ClientError::Offline("Unix socket unavailable".into()));
        self.project(result)
    }

    fn project(&mut self, result: Result<Snapshot, ClientError>) -> Frame {
        let managed = self.registry.is_some();
        let state = match result {
            Ok(s) if s.engine.state == orch_contract::EngineState::Offline => {
                return Frame::unavailable(DISCONNECTED, managed);
            }
            Ok(s) => s,
            Err(err) if err.is_busy() => return Frame::unavailable(BUSY, managed),
            Err(ClientError::ResponseTooLarge) => return Frame::unavailable(TOO_LARGE, managed),
            Err(ClientError::AccessDenied) => {
                return Frame::unavailable(i18n::access_denied(self.locale), managed);
            }
            Err(ClientError::ServerInternal) => return Frame::unavailable(INTERNAL, managed),
            Err(ClientError::Offline(_)) => return Frame::unavailable(DISCONNECTED, managed),
            Err(_) => return Frame::unavailable(INVALID, managed),
        };
        if self
            .cursor
            .as_ref()
            .is_some_and(|(run, seq)| run == &state.run_id && state.seq < *seq)
        {
            return Frame::unavailable(LATE, managed);
        }
        self.cursor = Some((state.run_id.clone(), state.seq));
        self.locale = state.modes.locale;
        let compatible = same_major(&state.contract_version, CONTRACT_VERSION);
        let mut notice = (!compatible).then_some("엔진과 화면 판이 다릅니다");
        let memory = self.registry.as_ref().map(|path| {
            if !compatible {
                return Vec::new();
            }
            let Some(rows) =
                registry(path).and_then(|text| self.attempts.sample(&state, &text).ok())
            else {
                notice = Some(MAP_ERROR);
                return Vec::new();
            };
            rows
        });
        Frame {
            state: Some(state),
            memory,
            notice,
            at: Instant::now(),
        }
    }

    pub fn start(mut self) -> io::Result<Feed> {
        let (tx, rx) = mpsc::sync_channel(1);
        let managed = self.registry.is_some();
        let (shutdown, stop) = mpsc::channel();
        thread::Builder::new()
            .name("maedeup-view".into())
            .spawn(move || {
                loop {
                    let frame = self.sample();
                    if tx.send(frame).is_err() {
                        break;
                    }
                    if !matches!(
                        stop.recv_timeout(INTERVAL),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        break;
                    }
                }
            })?;
        Ok(Feed {
            rx,
            managed,
            last: Instant::now(),
            expired: false,
            _shutdown: shutdown,
        })
    }
}

pub struct Feed {
    rx: Receiver<Frame>,
    managed: bool,
    last: Instant,
    expired: bool,
    // Dropping the sender wakes the worker immediately when it is idle.
    _shutdown: mpsc::Sender<()>,
}

impl Feed {
    pub fn poll(&mut self, ui: &mut Maedeup) {
        let mut latest = None;
        loop {
            match self.rx.try_recv() {
                Ok(f) => latest = Some(f),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if !self.expired {
                        Frame::unavailable(DISCONNECTED, self.managed).apply(ui);
                    }
                    self.expired = true;
                    return;
                }
            }
        }
        if let Some(ref f) = latest {
            self.last = f.at;
        }
        if self.last.elapsed() >= Duration::from_secs(5) {
            if !self.expired {
                Frame::unavailable(LATE, self.managed).apply(ui);
            }
            self.expired = true;
        } else if let Some(f) = latest {
            self.expired = false;
            f.apply(ui);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use orch_mock::MockEngine;
    use ratatui::{
        Terminal,
        backend::TestBackend,
        crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    };
    use serde_json::{Value, json};
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::net::UnixListener,
    };
    fn screen(ui: &Maedeup) -> String {
        let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
        let buf = t.draw(|f| f.render_widget(ui, f.area())).unwrap().buffer;
        let mut text = String::new();
        for y in 0..buf.area.height {
            let mut x = 0;
            while x < buf.area.width {
                let sym = buf[(x, y)].symbol();
                text.push_str(sym);
                x += ratatui::text::Span::raw(sym).width().max(1) as u16;
            }
            text.push('\n');
        }
        text
    }
    #[test]
    fn server_refusals_display_only_the_corresponding_fixed_notice() {
        let mut observer = Observer::new(PathBuf::new(), None);
        let mut ui = Maedeup::from_snapshot(None);
        ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        for (error, notice) in [
            (ClientError::Offline("engine busy".into()), BUSY),
            (ClientError::ResponseTooLarge, TOO_LARGE),
            (ClientError::ServerInternal, INTERNAL),
            (ClientError::AccessDenied, "접근 권한이 없습니다."),
            (ClientError::Offline("private".into()), DISCONNECTED),
            (ClientError::Protocol("private".into()), INVALID),
        ] {
            observer.project(Err(error)).apply(&mut ui);
            let frame = screen(&ui);
            assert!(frame.contains(notice), "{notice}");
            assert!(!frame.contains("private"));
        }
    }

    #[test]
    fn access_denied_uses_the_last_accepted_locale() {
        let mut observer = Observer::new(PathBuf::new(), None);
        let mut snap = MockEngine::load("home_running").unwrap().state().clone();
        snap.modes.locale = Locale::En;
        observer.project(Ok(snap));
        let frame = observer.project(Err(ClientError::AccessDenied));
        assert_eq!(frame.notice, Some("Access denied."));
        assert!(frame.state.is_none());
    }

    #[test]
    fn socket_to_terminal_is_read_only_and_drops_stale_workers() {
        let dir = std::env::temp_dir().join(format!("md-sock-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("s");
        let map = dir.join("workers");
        let server = UnixListener::bind(&path).unwrap();
        let mut s = MockEngine::load("home_running").unwrap().state().clone();
        s.contract_version = CONTRACT_VERSION.into();
        let sent = s.clone();
        fs::write(
            &map,
            json!({"run_id":s.run_id, "workers":[{"attempt_id":"A31","pid":std::process::id()}]})
                .to_string(),
        )
        .unwrap();
        let peer = thread::spawn(move || {
            let (sock, _) = server.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut input = BufReader::new(sock);
            for (op, result) in [
                (
                    "ux_hello",
                    json!({"protocol":1,"level":"readonly","reason":"readonly","contract_match":true,"contract_version":CONTRACT_VERSION}),
                ),
                ("ux_query", json!(sent)),
            ] {
                let mut raw = String::new();
                input.read_line(&mut raw).unwrap();
                let req: Value = serde_json::from_str(&raw).unwrap();
                assert_eq!(req["op"], op);
                if op == "ux_query" {
                    assert_eq!(req["args"], json!({"name":"snapshot"}));
                }
                writeln!(
                    input.get_mut(),
                    "{}",
                    json!({"v":1,"ok":true,"id":req["id"],"result":result})
                )
                .unwrap();
            }
            assert_eq!(input.read_line(&mut String::new()).unwrap(), 0);
        });
        let mut observer = Observer::new(path, Some(map.clone()));
        let mut ui = Maedeup::from_snapshot(None);
        ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let frame = observer.sample();
        peer.join().unwrap();
        assert!(frame.notice.is_none(), "{:?}", frame.notice);
        let row = &frame.memory.as_ref().unwrap()[0];
        assert!(row.label.contains("C00012"));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(row.bytes.is_some());
        frame.apply(&mut ui);
        let home = screen(&ui);
        assert!(home.contains("실행 4") && home.contains("실측") && !home.contains("시연 승인"));
        let mut stopped = s.clone();
        stopped.engine.state = orch_contract::EngineState::Offline;
        observer.project(Ok(stopped)).apply(&mut ui);
        assert!(!screen(&ui).contains("C00012"));
        fs::write(&map, "{").unwrap();
        observer.project(Ok(s.clone())).apply(&mut ui);
        let unavailable = screen(&ui);
        assert!(unavailable.contains(MAP_ERROR) && !unavailable.contains("실측"));
        s.seq += 5;
        observer.project(Ok(s.clone())).apply(&mut ui);
        s.seq -= 1;
        observer.project(Ok(s.clone())).apply(&mut ui);
        let late = screen(&ui);
        assert!(!late.contains("C00012") && late.contains(LATE));
        observer.sample().apply(&mut ui);
        let offline = screen(&ui);
        assert!(offline.contains(DISCONNECTED) && !offline.contains("실측"));
        s.run_id = "new".to_owned();
        s.engine.run_id = s.run_id.clone();
        s.contract_version = "9999.0".to_owned();
        let fresh = observer.project(Ok(s));
        assert!(fresh.state.is_some() && fresh.memory.as_ref().unwrap().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }
}
