//! Snapshot polling is isolated from drawing and input. No command, lease,
//! discovery or registration is sent to the daemon.
use super::{
    Maedeup,
    metrics::{AgentMemory, AttemptMap},
};
use crate::i18n::{self, ScreenText as T};
use orch_client::{ClientError, same_major};
use orch_contract::{CONTRACT_VERSION, Locale, Snapshot};
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant},
};

const SOCKET_INTERVAL: Duration = Duration::from_secs(2);
const LOCAL_INTERVAL: Duration = Duration::from_millis(500);
const MAX_AGE: Duration = Duration::from_secs(5);
#[cfg(unix)]
const NO_STATUS: T = T::LinkNoStatus;
const INVALID: T = T::LinkInvalid;
const DISCONNECTED: T = T::LinkOff;
const BUSY: T = T::LinkBusy;
const TOO_LARGE: T = T::LinkTooLarge;
const INTERNAL: T = T::LinkInternal;
const MAP_ERROR: T = T::LinkMap;
const LATE: T = T::LinkLate;

pub struct Observer {
    path: PathBuf,
    registry: Option<PathBuf>,
    attempts: AttemptMap,
    locale: Locale,
    cursor: Option<(String, i64)>,
    installation: Option<Installation>,
}

struct Installation {
    root: PathBuf,
    socket_seen: bool,
    p0: bool,
}

#[cfg(unix)]
impl Installation {
    // An absent socket is the only reason to consult the local store. Once a
    // socket or unusable endpoint is seen, retry that path for this session.
    fn use_local(&mut self, socket: &Path) -> io::Result<bool> {
        let present = self.socket_present(socket);
        if !matches!(present, Ok(false)) {
            self.socket_seen = true;
        }
        present.map(|_| !self.socket_seen)
    }

    fn local_frame(&mut self, socket: &Path, l: Locale) -> io::Result<Option<Frame>> {
        if !self.p0 && !self.socket_seen && !self.use_local(socket)? {
            self.p0 = orch_client::local::has_p0_worker(&self.root);
        }
        if self.p0 {
            self.socket_seen = true;
            return Ok(Some(match self.socket_present(socket)? {
                false => Frame::unavailable(DISCONNECTED.text(l), true),
                true => match orch_client::local::read_p0(&self.root, socket) {
                    Ok(status) => Frame {
                        state: Some(State::Local(Box::new(status))),
                        memory: None,
                        notice: None,
                        at: Instant::now(),
                    },
                    Err(ClientError::Offline(_)) => Frame::unavailable(DISCONNECTED.text(l), true),
                    Err(_) => Frame::unavailable(INVALID.text(l), true),
                },
            }));
        }
        if !self.use_local(socket)? {
            return Ok(None);
        }
        let status = orch_client::local::read(&self.root);
        // A resident manager may have appeared during the read.
        if !self.use_local(socket)? {
            return Ok(None);
        }
        Ok(Some(match status {
            Ok(status) => Frame {
                state: Some(State::Local(Box::new(status))),
                memory: None,
                notice: None,
                at: Instant::now(),
            },
            Err(_) => Frame::unavailable(NO_STATUS.text(l), true),
        }))
    }

    fn socket_present(&self, socket: &Path) -> io::Result<bool> {
        use std::os::unix::fs::FileTypeExt;
        let invalid = || io::Error::other("invalid manager endpoint");
        let relative = socket.strip_prefix(&self.root).map_err(|_| invalid())?;
        let mut path = self.root.clone();
        for part in std::iter::once(None).chain(relative.components().map(Some)) {
            if let Some(part) = part {
                let std::path::Component::Normal(name) = part else {
                    return Err(invalid());
                };
                path.push(name);
            }
            match path.symlink_metadata() {
                Ok(m) if path == socket && m.file_type().is_socket() => return Ok(true),
                Ok(m) if m.is_dir() && path != socket => {}
                Ok(_) => return Err(invalid()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e),
            }
        }
        Err(invalid())
    }
}

enum State {
    Socket(Box<Snapshot>),
    #[cfg(unix)]
    Local(Box<orch_client::local::Status>),
}

pub(super) struct Frame {
    state: Option<State>,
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

    pub(super) fn apply(self, ui: &mut Maedeup) {
        match self.state {
            Some(State::Socket(snapshot)) => ui.refresh(Some(&snapshot)),
            #[cfg(unix)]
            Some(State::Local(status)) => ui.refresh_local(&status),
            None => ui.refresh(None),
        }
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
            installation: None,
        }
    }

    #[cfg(unix)]
    pub(super) fn installation(root: PathBuf, socket: PathBuf) -> Self {
        Self {
            installation: Some(Installation {
                root,
                socket_seen: false,
                p0: false,
            }),
            ..Self::new(socket, None)
        }
    }

    #[cfg(unix)]
    pub(super) fn p0(mut self) -> Self {
        if let Some(i) = &mut self.installation {
            i.p0 = true;
        }
        self
    }

    fn managed(&self) -> bool {
        self.registry.is_some() || self.installation.is_some()
    }

    fn interval(&self) -> Duration {
        if self.installation.as_ref().is_some_and(|i| !i.socket_seen) {
            LOCAL_INTERVAL
        } else {
            SOCKET_INTERVAL
        }
    }

    pub(super) fn sample(&mut self) -> Frame {
        let at = Instant::now();
        let mut frame = self.read();
        if at.elapsed() >= MAX_AGE {
            return Frame::unavailable(LATE.text(self.locale), self.managed());
        }
        frame.at = at;
        frame
    }

    fn read(&mut self) -> Frame {
        #[cfg(unix)]
        if let Some(installation) = &mut self.installation {
            match installation.local_frame(&self.path, self.locale) {
                Err(_) => return Frame::unavailable(INVALID.text(self.locale), true),
                Ok(Some(frame)) => return frame,
                Ok(None) => {}
            }
        }
        #[cfg(unix)]
        let result = orch_client::read_snapshot(&self.path);
        #[cfg(not(unix))]
        let result = Err(ClientError::Offline("Unix socket unavailable".into()));
        self.project(result)
    }

    fn project(&mut self, result: Result<Snapshot, ClientError>) -> Frame {
        let managed = self.managed();
        let state = match result {
            Ok(s) if s.engine.state == orch_contract::EngineState::Offline => {
                return Frame::unavailable(DISCONNECTED.text(self.locale), managed);
            }
            Ok(s) => s,
            Err(err) if err.is_busy() => {
                return Frame::unavailable(BUSY.text(self.locale), managed);
            }
            Err(ClientError::ResponseTooLarge) => {
                return Frame::unavailable(TOO_LARGE.text(self.locale), managed);
            }
            Err(ClientError::AccessDenied) => {
                return Frame::unavailable(i18n::access_denied(self.locale), managed);
            }
            Err(ClientError::ServerInternal) => {
                return Frame::unavailable(INTERNAL.text(self.locale), managed);
            }
            Err(ClientError::Offline(_)) => {
                return Frame::unavailable(DISCONNECTED.text(self.locale), managed);
            }
            Err(_) => return Frame::unavailable(INVALID.text(self.locale), managed),
        };
        if self
            .cursor
            .as_ref()
            .is_some_and(|(run, seq)| run == &state.run_id && state.seq < *seq)
        {
            return Frame::unavailable(LATE.text(self.locale), managed);
        }
        self.cursor = Some((state.run_id.clone(), state.seq));
        self.locale = state.modes.locale;
        let compatible = same_major(&state.contract_version, CONTRACT_VERSION);
        let mut notice = (!compatible).then_some(T::LinkVersion.text(self.locale));
        let memory = self.registry.as_ref().map(|path| {
            if !compatible {
                return Vec::new();
            }
            let Some(rows) =
                registry(path).and_then(|text| self.attempts.sample(&state, &text).ok())
            else {
                notice = Some(MAP_ERROR.text(self.locale));
                return Vec::new();
            };
            rows
        });
        #[cfg(unix)]
        let memory = memory.or_else(|| {
            self.installation.as_ref().map(|i| {
                orch_client::local::registered(&i.root, &state)
                    .into_iter()
                    .map(|r| AgentMemory {
                        label: super::metrics::worker_label(
                            super::metrics::agent_code(&r.harness),
                            &r.card,
                            &r.attempt,
                        ),
                        bytes: r.bytes,
                    })
                    .collect()
            })
        });
        Frame {
            state: Some(State::Socket(Box::new(state))),
            memory: memory.or_else(|| managed.then(Vec::new)),
            notice,
            at: Instant::now(),
        }
    }

    pub(super) fn start(mut self) -> io::Result<Feed> {
        let (tx, rx) = mpsc::sync_channel(1);
        let managed = self.managed();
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
                        stop.recv_timeout(self.interval()),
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

pub(super) struct Feed {
    rx: Receiver<Frame>,
    managed: bool,
    last: Instant,
    expired: bool,
    // Dropping the sender wakes the worker immediately when it is idle.
    _shutdown: mpsc::Sender<()>,
}

impl Feed {
    pub(super) fn poll(&mut self, ui: &mut Maedeup) {
        let mut latest = None;
        loop {
            match self.rx.try_recv() {
                Ok(f) => latest = Some(f),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if !self.expired {
                        Frame::unavailable(DISCONNECTED.text(ui.locale), self.managed).apply(ui);
                    }
                    self.expired = true;
                    return;
                }
            }
        }
        if let Some(ref f) = latest {
            self.last = f.at;
        }
        if self.last.elapsed() >= MAX_AGE {
            if !self.expired {
                Frame::unavailable(LATE.text(ui.locale), self.managed).apply(ui);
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
            (
                ClientError::Offline("engine busy".into()),
                BUSY.text(Locale::Ko),
            ),
            (ClientError::ResponseTooLarge, TOO_LARGE.text(Locale::Ko)),
            (ClientError::ServerInternal, INTERNAL.text(Locale::Ko)),
            (ClientError::AccessDenied, "접근 권한이 없습니다."),
            (
                ClientError::Offline("private".into()),
                DISCONNECTED.text(Locale::Ko),
            ),
            (
                ClientError::Protocol("private".into()),
                INVALID.text(Locale::Ko),
            ),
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
    fn automatic_lookup_never_reverts_to_the_store_after_a_socket_or_a_refusal() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("md-route-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let path = root.join("s");
        let mut observer = Observer::installation(root.clone(), path.clone());
        assert_eq!(observer.interval(), LOCAL_INTERVAL);
        assert_eq!(observer.sample().notice, Some(NO_STATUS.text(Locale::Ko)));
        assert!(root.read_dir().unwrap().next().is_none());

        let server = UnixListener::bind(&path).unwrap();
        let peer = thread::spawn(move || {
            let (mut sock, _) = server.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            BufReader::new(&sock).read_line(&mut String::new()).unwrap();
            sock.write_all(b"not a protocol response\n").unwrap();
        });
        assert_eq!(observer.sample().notice, Some(INVALID.text(Locale::Ko)));
        peer.join().unwrap();
        assert_eq!(observer.interval(), SOCKET_INTERVAL);
        fs::remove_file(&path).unwrap();
        assert_eq!(
            observer.sample().notice,
            Some(DISCONNECTED.text(Locale::Ko))
        );

        let mut other = Observer::installation(root.clone(), path.clone());
        symlink(root.join("missing"), &path).unwrap();
        assert_eq!(other.sample().notice, Some(INVALID.text(Locale::Ko)));
        fs::remove_file(&path).unwrap();
        assert_eq!(other.sample().notice, Some(DISCONNECTED.text(Locale::Ko)));
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn automatic_frames_clear_local_samples_on_source_changes_and_expiry() {
        let mut observer = Observer::installation("unused".into(), "unused/s".into());
        let state = MockEngine::load("home_running").unwrap().state().clone();
        let mut ui = Maedeup::from_snapshot(None);
        ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let old = || {
            vec![AgentMemory {
                label: "stale".into(),
                bytes: Some(512),
            }]
        };
        ui.set_local_memory(old());
        observer.project(Ok(state.clone())).apply(&mut ui);
        assert!(ui.local.is_empty());
        assert!(screen(&ui).contains("C00012"));

        let (tx, rx) = mpsc::sync_channel(1);
        let (shutdown, _stop) = mpsc::channel();
        let mut feed = Feed {
            rx,
            managed: true,
            last: Instant::now(),
            expired: false,
            _shutdown: shutdown,
        };
        ui.set_local_memory(old());
        let mut delayed = observer.project(Ok(state.clone()));
        delayed.at -= MAX_AGE;
        tx.send(delayed).unwrap();
        feed.poll(&mut ui);
        assert!(ui.local.is_empty());
        let stale = screen(&ui);
        assert!(stale.contains(LATE.text(Locale::Ko)) && !stale.contains("C00012"));

        tx.send(observer.project(Ok(state))).unwrap();
        feed.poll(&mut ui);
        assert!(screen(&ui).contains("C00012"));
        ui.set_local_memory(old());
        drop(tx);
        feed.poll(&mut ui);
        assert!(ui.local.is_empty() && !screen(&ui).contains("C00012"));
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
        let child = super::super::metrics::TestWorker::ready();
        fs::write(
            &map,
            json!({"run_id":s.run_id, "workers":[{"attempt_id":"A31","pid":child.pid()}]})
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
        assert!(unavailable.contains(MAP_ERROR.text(Locale::Ko)) && !unavailable.contains("실측"));
        s.seq += 5;
        observer.project(Ok(s.clone())).apply(&mut ui);
        s.seq -= 1;
        observer.project(Ok(s.clone())).apply(&mut ui);
        let late = screen(&ui);
        assert!(!late.contains("C00012") && late.contains(LATE.text(Locale::Ko)));
        observer.sample().apply(&mut ui);
        let offline = screen(&ui);
        assert!(offline.contains(DISCONNECTED.text(Locale::Ko)) && !offline.contains("실측"));
        s.run_id = "new".to_owned();
        s.engine.run_id = s.run_id.clone();
        s.contract_version = "9999.0".to_owned();
        let fresh = observer.project(Ok(s));
        assert!(fresh.state.is_some() && fresh.memory.as_ref().unwrap().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }
}
