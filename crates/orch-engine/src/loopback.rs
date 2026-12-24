//! HTTP on this machine only: the requests of a proof to the server it started (DESIGN.md
//! §27.8 rule 9), and the stand-ins the checks and proofs call in the place of an outside
//! service (§24.2 item 3).

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use orch_contract::MockBoundary;
use orch_store::write::kv_set;
use orch_store::{Connection, StoreError, Transaction, read};
use serde_json::json;

use crate::diff::valid_relative_path;

/// The most read of one answer.
const ANSWER_MAX: usize = 1024 * 1024;
/// The most a client of a stand-in may send.
const REQUEST_MAX: usize = 1024 * 1024;
/// How long a stand-in waits for the rest of a request.
const REQUEST_WAIT: Duration = Duration::from_secs(10);

/// A path inside an app: from its root, without anything that could name another host.
#[must_use]
pub fn valid_route(route: &str) -> bool {
    route.starts_with('/')
        && !route.starts_with("//")
        && route.len() <= 2_000
        && route.bytes().all(|b| b.is_ascii_graphic() && b != b'\\')
}

/// A port nothing listens on now.
///
/// # Errors
/// When this machine gives none.
pub fn free_port() -> io::Result<u16> {
    Ok(TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port())
}

/// What a server answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub status: i64,
    pub body: Vec<u8>,
}

/// One request to the server on `port` of this machine.
///
/// # Errors
/// When there is no whole answer before `until`.
pub fn ask(port: u16, method: &str, route: &str, until: Instant) -> io::Result<Answer> {
    let left = || {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::from(ErrorKind::TimedOut));
        }
        Ok(left)
    };
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&address, left()?)?;
    stream.set_write_timeout(Some(left()?))?;
    // An answer to HTTP/1.0 is never cut into chunks and ends with the connection.
    stream.write_all(
        format!("{method} {route} HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\nAccept: */*\r\n\r\n")
            .as_bytes(),
    )?;
    let mut all = Vec::new();
    let mut part = [0; 8192];
    loop {
        if let Some((head, body)) = split(&all) {
            // Some servers keep the connection all the same.
            let whole = length(head).is_some_and(|n| all.len() - body >= n);
            if whole || method == "HEAD" || all.len() >= ANSWER_MAX {
                break;
            }
        } else if all.len() >= ANSWER_MAX {
            break;
        }
        stream.set_read_timeout(Some(left()?))?;
        match stream.read(&mut part) {
            Ok(0) => break,
            Ok(n) => all.extend_from_slice(&part[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let (head, body) = split(&all).ok_or(ErrorKind::InvalidData)?;
    let status = head
        .strip_prefix("HTTP/")
        .and_then(|line| line.split_ascii_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or(ErrorKind::InvalidData)?;
    Ok(Answer {
        status,
        body: all.split_off(body),
    })
}

/// The head of a message, and where its body starts.
fn split(message: &[u8]) -> Option<(&str, usize)> {
    let end = message.windows(4).position(|w| w == b"\r\n\r\n")?;
    Some((std::str::from_utf8(&message[..end]).ok()?, end + 4))
}

fn length(head: &str) -> Option<usize> {
    head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse().ok())?
    })
}

/// The stand-ins of one run. They end with this value.
pub struct Stubs {
    vars: Vec<(String, String)>,
    ports: Vec<u16>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Stubs {
    /// Serve the answers `mocks` keep in `tree`, each on a port of its own.
    ///
    /// # Errors
    /// When a port or a thread cannot be had.
    pub fn start(mocks: &[MockBoundary], tree: &Path) -> io::Result<Self> {
        let mut stubs = Self {
            vars: Vec::new(),
            ports: Vec::new(),
            stop: Arc::default(),
            threads: Vec::new(),
        };
        for mock in mocks.iter().filter(|m| valid_mock(m)) {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            let port = listener.local_addr()?.port();
            let folder = tree.join(&mock.fixture_dir);
            let stop = Arc::clone(&stubs.stop);
            stubs.threads.push(
                std::thread::Builder::new()
                    .name("orch-stub".to_owned())
                    .spawn(move || serve(&listener, &folder, &stop))?,
            );
            stubs.ports.push(port);
            let address = format!("http://127.0.0.1:{port}");
            stubs.vars.push((mock.base_url_env.clone(), address));
        }
        Ok(stubs)
    }

    /// The address variables of the services, now naming the stand-ins.
    #[must_use]
    pub fn vars(&self) -> &[(String, String)] {
        &self.vars
    }
}

impl Drop for Stubs {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for port in &self.ports {
            // Wakes the thread that waits for a client.
            let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, *port));
        }
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// Whether a stand-in may be made: it changes the address of a service and nothing else, and
/// its answers are files of the repository.
#[must_use]
pub fn valid_mock(mock: &MockBoundary) -> bool {
    let name = &mock.base_url_env;
    name.ends_with("_URL")
        && name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_uppercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && valid_relative_path(&mock.fixture_dir)
}

fn serve(listener: &TcpListener, folder: &Path, stop: &AtomicBool) {
    for client in listener.incoming() {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let Ok(client) = client else { continue };
        let folder = folder.to_path_buf();
        // A client that only opens a connection must not hold back the next one.
        let _ = std::thread::Builder::new()
            .name("orch-stub-call".to_owned())
            .spawn(move || answer(client, &folder));
    }
}

fn answer(mut client: TcpStream, folder: &Path) -> io::Result<()> {
    client.set_read_timeout(Some(REQUEST_WAIT))?;
    client.set_write_timeout(Some(REQUEST_WAIT))?;
    let mut all = Vec::new();
    let mut part = [0; 8192];
    // The whole request is read: closing on unread bytes can cost the client the answer.
    let head = loop {
        if let Some((head, body)) = split(&all)
            && all.len() - body >= length(head).unwrap_or(0)
        {
            break head;
        }
        let n = client.read(&mut part)?;
        if n == 0 || all.len() > REQUEST_MAX {
            return Err(ErrorKind::InvalidData.into());
        }
        all.extend_from_slice(&part[..n]);
    };
    let mut words = head.split_ascii_whitespace();
    let (method, target) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
    let found = fixture(folder, method, target);
    let (status, kind, body) = match &found {
        Some((path, body)) if path.extension().is_some_and(|e| e == "json") => {
            ("200 OK", "application/json", body.as_slice())
        }
        Some((_, body)) => ("200 OK", "text/plain; charset=utf-8", body.as_slice()),
        None => (
            "404 Not Found",
            "application/json",
            br#"{"error":"no answer is kept for this request"}"#.as_slice(),
        ),
    };
    write!(
        client,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    if method != "HEAD" {
        client.write_all(body)?;
    }
    client.flush()
}

/// The file with the answer: `GET /v1/items?page=2` is `v1/items.json` or `v1/items`, and any
/// other method is part of the name, as in `v1/items.post.json`. The root is `index`.
fn fixture(folder: &Path, method: &str, target: &str) -> Option<(PathBuf, Vec<u8>)> {
    let path = target.split(['?', '#']).next()?.trim_matches('/');
    let path = if path.is_empty() { "index" } else { path };
    if !valid_relative_path(path) {
        return None;
    }
    let names = match method {
        "GET" | "HEAD" => vec![format!("{path}.json"), path.to_owned()],
        _ => vec![format!("{path}.{}.json", method.to_ascii_lowercase())],
    };
    let root = folder.canonicalize().ok()?;
    names.iter().find_map(|name| {
        let file = root.join(name).canonicalize().ok()?;
        // A link in the repository could lead out of it.
        (file.starts_with(&root) && file.is_file()).then_some(())?;
        let body = std::fs::read(&file).ok()?;
        Some((file, body))
    })
}

fn key(repo: &str) -> String {
    format!("repo:{repo}:api_mocks")
}

/// The services that the checks of a repository never call. They outlive the goal that named
/// them, as its tests do.
///
/// # Errors
/// When the store cannot be read.
pub fn mocks(conn: &Connection, repo: &str) -> Result<Vec<MockBoundary>, StoreError> {
    let kept = read::kv_get(conn, &key(repo))?;
    Ok(kept
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default())
}

/// Keep the services of a new design beside those of the ones before. The later one counts
/// when two use the same variable.
pub(crate) fn keep_mocks(
    tx: &Transaction<'_>,
    repo: &str,
    new: &[MockBoundary],
    now: f64,
) -> Result<(), StoreError> {
    if new.is_empty() {
        return Ok(());
    }
    let mut all = mocks(tx, repo)?;
    all.retain(|old| new.iter().all(|n| n.base_url_env != old.base_url_env));
    all.extend_from_slice(new);
    kv_set(tx, &key(repo), &json!(all), now)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn mock(variable: &str, folder: &str) -> MockBoundary {
        MockBoundary {
            name: "weather".to_owned(),
            base_url_env: variable.to_owned(),
            fixture_dir: folder.to_owned(),
        }
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(20)
    }

    #[test]
    fn a_stand_in_answers_with_the_files_of_the_repository() {
        let tree = tempfile::tempdir().unwrap();
        let folder = tree.path().join("tests/weather");
        fs::create_dir_all(folder.join("v1")).unwrap();
        fs::write(folder.join("v1/today.json"), r#"{"sky":"clear"}"#).unwrap();
        fs::write(folder.join("v1/report.post.json"), "{}").unwrap();
        fs::write(folder.join("index"), "weather").unwrap();
        fs::write(tree.path().join("secret"), "no").unwrap();
        std::os::unix::fs::symlink(tree.path().join("secret"), folder.join("out")).unwrap();

        let stubs = Stubs::start(&[mock("WEATHER_URL", "tests/weather")], tree.path()).unwrap();
        let [(name, address)] = stubs.vars() else {
            panic!("one address")
        };
        assert_eq!(name, "WEATHER_URL");
        let port: u16 = address
            .strip_prefix("http://127.0.0.1:")
            .unwrap()
            .parse()
            .unwrap();
        let call = |method, route| {
            let answer = ask(port, method, route, soon()).unwrap();
            (answer.status, String::from_utf8(answer.body).unwrap())
        };
        assert_eq!(
            call("GET", "/v1/today?city=seoul"),
            (200, r#"{"sky":"clear"}"#.to_owned())
        );
        assert_eq!(call("HEAD", "/v1/today"), (200, String::new()));
        assert_eq!(call("POST", "/v1/report"), (200, "{}".to_owned()));
        assert_eq!(call("GET", "/"), (200, "weather".to_owned()));
        for (method, route) in [
            ("GET", "/v1/report"),
            ("POST", "/v1/today"),
            ("GET", "/../secret"),
            ("GET", "/out"),
        ] {
            assert_eq!(call(method, route).0, 404, "{method} {route}");
        }
        drop(stubs);
        assert!(ask(port, "GET", "/", Instant::now() + Duration::from_secs(1)).is_err());
    }

    #[test]
    fn a_stand_in_changes_an_address_and_nothing_else() {
        for (variable, folder, valid) in [
            ("WEATHER_URL", "tests/weather", true),
            ("PATH", "tests/weather", false),
            ("weather_URL", "tests/weather", false),
            ("WEATHER_URL", "../weather", false),
            ("WEATHER_URL", "/tmp", false),
        ] {
            assert_eq!(
                valid_mock(&mock(variable, folder)),
                valid,
                "{variable} {folder}"
            );
        }
        let stubs = Stubs::start(&[mock("PATH", "x")], Path::new("/")).unwrap();
        assert!(stubs.vars().is_empty());
    }

    #[test]
    fn a_server_that_says_nothing_does_not_hold_the_proof() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let until = Instant::now() + Duration::from_millis(200);
        assert!(ask(port, "GET", "/", until).is_err());
    }

    #[test]
    fn a_route_stays_inside_the_app() {
        for route in ["/", "/places?q=a", "/a/b.html"] {
            assert!(valid_route(route), "{route}");
        }
        for route in ["", "places", "//example.com", "/a b", "/a\r\nX: 1", "/\\x"] {
            assert!(!valid_route(route), "{route}");
        }
    }

    #[test]
    fn the_services_of_a_repository_outlive_a_goal() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = orch_store::open(dir.path().join("orch.db")).unwrap();
        orch_store::migrate(&mut db).unwrap();
        let mut keep = |new: &[MockBoundary]| {
            orch_store::write(&mut db, |tx| keep_mocks(tx, "R1", new, 1.0)).unwrap();
            mocks(&db, "R1").unwrap()
        };
        let (a, b) = (mock("A_URL", "a"), mock("B_URL", "b"));
        assert!(keep(&[]).is_empty());
        keep(std::slice::from_ref(&a));
        assert_eq!(keep(std::slice::from_ref(&b)), [a, b.clone()]);
        let moved = mock("A_URL", "other");
        assert_eq!(keep(std::slice::from_ref(&moved)), [b, moved]);
    }
}
