//! Stop and pause from the human socket (DESIGN §11.2, §27.5; port of the v4 reference
//! `manager/ops.py` `_op_pause` and `_op_stop`, `manager/core.py` `apply_stop_all`, `paused`
//! and `_write_stop_file`).
//!
//! The database effects are the reference's: a stop row and a `stopped` event, or the
//! `paused` key and a `paused` event, in one transaction. Telling running attempts to stop
//! belongs to the manager loop (S5a): the caller passes how many attempts are running and
//! signals them itself.
//!
//! One difference by design (PORTING.md R5): the reference's full-stop event carries the
//! reason as a Korean sentence ("a person stopped it"); here it carries the key
//! [`HUMAN_STOP_REASON`].

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use orch_contract::ids::Kind;
use orch_contract::{
    ActionError, ActionParams, ActionRequest, ActionResponse, ActionStatus, MessageKey, MessageRef,
};
use orch_store::write::{self as store, StopScope};
use orch_store::{Connection, StoreError, Transaction, read};
use serde_json::{Map, Value, json};

use crate::events::{self, EmitError, Level};

/// The `kv` key that holds the pause (`{"since": <time>}`).
pub const PAUSE_KV_KEY: &str = "paused";

/// The reason a full stop from the human socket records.
pub const HUMAN_STOP_REASON: &str = "human";

/// Seconds the socket waits for the main loop to record a stop before it writes the
/// stop-request file instead (`STOP_ANSWER_S`).
pub const STOP_ANSWER_S: f64 = 2.0;

/// Why a stop or pause was not recorded.
#[derive(Debug)]
pub enum ControlError {
    /// An unknown scope, a full stop with a target or a partial stop without one.
    BadRequest(&'static str),
    /// The card or offering to stop is not there.
    NotFound,
    Emit(EmitError),
    Store(StoreError),
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadRequest(why) => f.write_str(why),
            Self::NotFound => f.write_str("no such stop target"),
            Self::Emit(e) => write!(f, "{e}"),
            Self::Store(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ControlError {}

impl From<StoreError> for ControlError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<EmitError> for ControlError {
    fn from(e: EmitError) -> Self {
        match e {
            EmitError::Store(s) => Self::Store(s),
            other => Self::Emit(other),
        }
    }
}

/// Python's truth value of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// The manager is paused: the `paused` key holds a true value.
///
/// # Errors
/// A database failure or a `kv` value that is not JSON.
pub fn paused(conn: &Connection) -> Result<bool, StoreError> {
    Ok(read::kv_get(conn, PAUSE_KV_KEY)?.is_some_and(|v| truthy(&v)))
}

/// Pause: when not paused yet, set the key and record a `paused` event. Returns whether
/// this call paused (the reference answers `{"paused": true}` either way).
///
/// # Errors
/// A database failure.
pub fn pause(tx: &Transaction<'_>, now: f64) -> Result<bool, ControlError> {
    if paused(tx)? {
        return Ok(false);
    }
    store::kv_set(tx, PAUSE_KV_KEY, &json!({ "since": now }), now)?;
    events::emit(
        tx,
        "paused",
        Level::Info,
        &BTreeMap::new(),
        &Map::new(),
        now,
    )?;
    Ok(true)
}

/// What a recorded stop covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stopped {
    pub scope: StopScope,
    pub target: Option<String>,
    /// The stop row (an identical active stop is reused).
    pub stop_id: i64,
}

/// The vendors a vendor stop may name: the reference's `control.schema.VENDORS`, and
/// `openai`, the vendor of the Codex adapter, which the port runs and the reference does not.
pub const STOP_VENDORS: &[&str] = &["anthropic", "google", "openai"];

/// Record a stop. As the reference checks a request before it stops anything
/// (`human.protocol._scope_target`), a full stop (`scope` "all") names no target and a
/// partial stop names one: a card or an offering that exists, or a vendor in
/// [`STOP_VENDORS`]. `running` is how many attempts are running, recorded in a full stop's
/// event.
///
/// # Errors
/// [`ControlError::BadRequest`] for an unknown scope, a full stop with a target, a partial
/// stop without one or an unknown vendor; [`ControlError::NotFound`] for a card or offering
/// that does not exist; or a database failure.
pub fn stop(
    tx: &Transaction<'_>,
    scope: &str,
    target: Option<&str>,
    running: i64,
    now: f64,
) -> Result<Stopped, ControlError> {
    let scope = StopScope::parse(scope).ok_or(ControlError::BadRequest("unknown stop scope"))?;
    let target = match (scope, target) {
        (StopScope::All, None) => None,
        (StopScope::All, Some(_)) => {
            return Err(ControlError::BadRequest("a full stop names no target"));
        }
        (_, None) => return Err(ControlError::BadRequest("a partial stop needs a target")),
        (StopScope::Vendor, Some(t)) if !STOP_VENDORS.contains(&t) => {
            return Err(ControlError::BadRequest("unknown vendor"));
        }
        (StopScope::Card, Some(t)) if read::get_card(tx, t)?.is_none() => {
            return Err(ControlError::NotFound);
        }
        (StopScope::Offering, Some(t)) if !read::offering_exists(tx, t)? => {
            return Err(ControlError::NotFound);
        }
        (_, Some(t)) => Some(t),
    };
    let (subjects, payload) = match target {
        None => (
            subjects_of("all"),
            json!({ "reason": HUMAN_STOP_REASON, "attempts": running }),
        ),
        Some(t) => (subjects_of(scope.as_str()), json!({ "target": t })),
    };
    // A stop already in force is the same stop: the stop-request file and the screen's
    // request for one full stop both reach here, and it is recorded once (§11.2).
    let again = read::active_stops(tx)?
        .iter()
        .any(|s| s.scope == scope.as_str() && s.target.as_deref() == target);
    let stop_id = store::add_stop(tx, scope, target, now)?;
    let Value::Object(payload) = payload else {
        unreachable!("a JSON object literal")
    };
    if !again {
        events::emit(tx, "stopped", Level::Warn, &subjects, &payload, now)?;
    }
    Ok(Stopped {
        scope,
        target: target.map(str::to_string),
        stop_id,
    })
}

fn subjects_of(scope: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("scope".to_string(), scope.to_string())])
}

/// The stop-request file the socket writes when the main loop does not record a full stop
/// within [`STOP_ANSWER_S`]: created only if absent (`O_EXCL`), never through a symlink,
/// mode 0600, holding `stop <unix time>`. Returns `false` when the file was already there.
///
/// # Errors
/// Any other I/O failure.
pub fn write_stop_file(path: &Path, now: f64) -> io::Result<bool> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path);
    let mut file = match file {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => return Err(e),
    };
    file.write_all(format!("stop {now:.0}\n").as_bytes())?;
    Ok(true)
}

fn message(key: MessageKey) -> MessageRef {
    MessageRef {
        key,
        args: BTreeMap::new(),
        text_args: BTreeMap::new(),
    }
}

/// A `rejected` answer with the error `code` and its sentence's key.
pub(crate) fn rejected(request_id: String, code: &str, key: MessageKey) -> ActionResponse {
    ActionResponse {
        request_id,
        status: ActionStatus::Rejected,
        receipt: None,
        error: Some(ActionError {
            code: code.to_string(),
            message: message(key),
        }),
        challenge: None,
        effects: Vec::new(),
        result: None,
    }
}

/// A `done` answer with no result.
pub(crate) fn done(request_id: String) -> ActionResponse {
    ActionResponse {
        request_id,
        status: ActionStatus::Done,
        receipt: None,
        error: None,
        challenge: None,
        effects: Vec::new(),
        result: None,
    }
}

/// Whether the request's own target agrees with its parameters, as the screen checks it
/// (`orch-tui` `link::validate::scoped_target`): a full stop, a pause, and a vendor or
/// offering stop have no target of their own, and a card stop's is that same card.
fn request_target_agrees(req: &ActionRequest) -> bool {
    match (&req.target, &req.params) {
        (None, _) => true,
        (
            Some(t),
            ActionParams::Stop {
                scope,
                target: Some(id),
            },
        ) => scope == "card" && t.kind == Kind::Card && t.id == *id,
        (Some(_), _) => false,
    }
}

/// Answer a `stop` or `pause` action on `conn`, in one `BEGIN IMMEDIATE` transaction.
/// `None` for any other action. A refused stop is a `rejected` answer (`bad_request` or
/// `not_found`); a database failure is an error for the socket to answer `internal`.
///
/// # Errors
/// A database failure.
pub fn act(
    conn: &mut Connection,
    req: &ActionRequest,
    running: i64,
    now: f64,
) -> Option<Result<ActionResponse, ControlError>> {
    let id = req.request_id.clone();
    if matches!(
        req.params,
        ActionParams::Pause { .. } | ActionParams::Stop { .. }
    ) && !request_target_agrees(req)
    {
        return Some(Ok(rejected(id, "bad_request", MessageKey::ErrorBadRequest)));
    }
    // A refused stop must leave nothing behind, so the transaction is rolled back on it.
    let mut refused = None;
    let outcome = match &req.params {
        // The reference's pause takes no arguments: it pauses the whole queue, which an
        // action writes as scope "all" with no target. Anything narrower is refused rather
        // than taken for a pause of everything.
        ActionParams::Pause { scope, target } if scope != "all" || target.is_some() => {
            return Some(Ok(rejected(id, "bad_request", MessageKey::ErrorBadRequest)));
        }
        ActionParams::Pause { .. } => orch_store::write(conn, |tx| {
            pause(tx, now)
                .map(|_| ())
                .or_else(|e| keep(&mut refused, e))
        }),
        ActionParams::Stop { scope, target } => orch_store::write(conn, |tx| {
            stop(tx, scope, target.as_deref(), running, now)
                .map(|_| ())
                .or_else(|e| keep(&mut refused, e))
        }),
        _ => return None,
    };
    Some(match (outcome, refused) {
        (Ok(()), _) => Ok(done(id)),
        (Err(_), Some(ControlError::NotFound)) => {
            Ok(rejected(id, "not_found", MessageKey::ErrorNotFound))
        }
        // An unknown scope, a target where none or another belongs, or a target the event
        // log refuses (not ASCII, or not a name).
        (Err(_), Some(ControlError::BadRequest(_) | ControlError::Emit(_))) => {
            Ok(rejected(id, "bad_request", MessageKey::ErrorBadRequest))
        }
        (Err(_), Some(e)) => Err(e),
        (Err(e), None) => Err(ControlError::Store(e)),
    })
}

/// Keep a refusal and fail the transaction so that it rolls back.
fn keep(slot: &mut Option<ControlError>, e: ControlError) -> Result<(), StoreError> {
    let out = match &e {
        ControlError::Store(_) => Err(StoreError::Invalid("stop or pause failed")),
        _ => Err(StoreError::Invalid("stop or pause refused")),
    };
    *slot = Some(e);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_contract::{ActionKind, Expect, TargetRef};

    fn db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut conn = orch_store::open(dir.path().join("orch.db")).expect("open");
        orch_store::migrate(&mut conn).expect("migrate");
        (dir, conn)
    }

    fn request(params: ActionParams) -> ActionRequest {
        ActionRequest {
            request_id: "r1".to_string(),
            action: params.action(),
            item_id: None,
            target: None,
            params,
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        }
    }

    fn stop_req(scope: &str, target: Option<&str>) -> ActionRequest {
        request(ActionParams::Stop {
            scope: scope.to_string(),
            target: target.map(str::to_string),
        })
    }

    fn events(conn: &Connection) -> Vec<(String, String, String, String)> {
        let mut st = conn
            .prepare("SELECT kind, level, subject_ids, payload FROM events ORDER BY n")
            .expect("prepare");
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .expect("query")
            .map(|r| r.expect("row"))
            .collect()
    }

    fn stops(conn: &Connection) -> Vec<(String, Option<String>)> {
        read::active_stops(conn)
            .expect("stops")
            .into_iter()
            .map(|s| (s.scope, s.target))
            .collect()
    }

    fn add_offering(conn: &Connection, id: &str) {
        conn.execute(
            "INSERT INTO offerings(id, harness, route, model_alias, model, model_vendor, \
             limit_owner, updated_at) VALUES (?, 'claude', 'r', 'a', 'm', 'v', 'o', 1.0)",
            [id],
        )
        .expect("offering");
    }

    #[test]
    fn a_request_target_names_the_same_card_or_nothing() {
        let (_d, mut conn) = db();
        add_offering(&conn, "claude-opus");
        let card = |id: &str| TargetRef {
            kind: Kind::Card,
            id: id.to_string(),
        };
        let pause = |target: Option<&str>| ActionParams::Pause {
            scope: "all".into(),
            target: target.map(str::to_string),
        };
        let stop = |scope: &str, target: Option<&str>| ActionParams::Stop {
            scope: scope.into(),
            target: target.map(str::to_string),
        };
        // The card's id, but not as a card.
        let goal = TargetRef {
            kind: Kind::Goal,
            id: "C00001".into(),
        };
        let cases = [
            (stop("all", None), card("C00001"), "bad_request"),
            (pause(None), card("C00001"), "bad_request"),
            (
                stop("vendor", Some("openai")),
                card("C00001"),
                "bad_request",
            ),
            // Even a target that spells the vendor: only a card stop has one.
            (
                stop("vendor", Some("openai")),
                card("openai"),
                "bad_request",
            ),
            (
                stop("offering", Some("claude-opus")),
                card("C00001"),
                "bad_request",
            ),
            (stop("card", Some("C00001")), card("C00002"), "bad_request"),
            (stop("card", Some("C00001")), goal, "bad_request"),
            // The same card passes this check and is then looked up.
            (stop("card", Some("C00001")), card("C00001"), "not_found"),
        ];
        for (params, target, code) in cases {
            let mut req = request(params);
            req.target = Some(target);
            let out = act(&mut conn, &req, 0, 3.0)
                .expect("handled")
                .expect("answered");
            assert_eq!(out.status, ActionStatus::Rejected, "{req:?}");
            assert_eq!(out.error.expect("error").code, code, "{req:?}");
        }
        assert!(stops(&conn).is_empty());
        assert!(events(&conn).is_empty());
        assert!(!paused(&conn).expect("paused"));
    }

    #[test]
    fn a_pause_narrower_than_the_queue_is_refused() {
        let (_d, mut conn) = db();
        for (scope, target) in [
            ("card", Some("C00001")),
            ("card", None),
            ("vendor", Some("openai")),
            ("all", Some("C00001")),
            ("", None),
        ] {
            let out = act(
                &mut conn,
                &request(ActionParams::Pause {
                    scope: scope.into(),
                    target: target.map(str::to_string),
                }),
                0,
                10.0,
            )
            .expect("handled")
            .expect("answered");
            assert_eq!(out.status, ActionStatus::Rejected, "{scope} {target:?}");
            assert_eq!(out.error.expect("error").code, "bad_request");
        }
        assert!(!paused(&conn).expect("paused"));
        assert!(events(&conn).is_empty());
    }

    #[test]
    fn pause_sets_the_key_once_and_records_one_event() {
        let (_d, mut conn) = db();
        assert!(!paused(&conn).expect("paused"));
        for _ in 0..2 {
            let out = act(
                &mut conn,
                &request(ActionParams::Pause {
                    scope: "all".into(),
                    target: None,
                }),
                0,
                10.0,
            )
            .expect("handled")
            .expect("ok");
            assert_eq!(out.status, ActionStatus::Done);
        }
        assert!(paused(&conn).expect("paused"));
        assert_eq!(
            read::kv_get(&conn, PAUSE_KV_KEY).expect("kv"),
            Some(json!({"since": 10.0}))
        );
        let ev = events(&conn);
        assert_eq!(ev.len(), 1);
        assert_eq!(
            (ev[0].0.as_str(), ev[0].1.as_str(), ev[0].3.as_str()),
            ("paused", "info", "{}")
        );
    }

    #[test]
    fn a_false_pause_value_is_not_paused() {
        let (_d, mut conn) = db();
        for v in [
            json!(null),
            json!(false),
            json!(0),
            json!(""),
            json!({}),
            json!([]),
        ] {
            orch_store::write(&mut conn, |tx| store::kv_set(tx, PAUSE_KV_KEY, &v, 1.0))
                .expect("kv");
            assert!(!paused(&conn).expect("paused"), "{v}");
        }
        orch_store::write(&mut conn, |tx| {
            store::kv_set(tx, PAUSE_KV_KEY, &json!(1), 1.0)
        })
        .expect("kv");
        assert!(paused(&conn).expect("paused"));
    }

    #[test]
    fn stop_all_records_the_reason_key_and_the_running_count() {
        let (_d, mut conn) = db();
        // As the reference's request check: a full stop names no target, and a refused one
        // records nothing.
        for target in ["C00001", "", "openai"] {
            let out = act(&mut conn, &stop_req("all", Some(target)), 3, 4.0)
                .expect("handled")
                .expect("answered");
            assert_eq!(out.status, ActionStatus::Rejected, "{target:?}");
            assert_eq!(out.error.expect("error").code, "bad_request");
        }
        assert!(stops(&conn).is_empty());
        assert!(events(&conn).is_empty());
        let out = act(&mut conn, &stop_req("all", None), 3, 5.0)
            .expect("handled")
            .expect("ok");
        assert_eq!(out.status, ActionStatus::Done);
        assert_eq!(stops(&conn), vec![("all".to_string(), None)]);
        let ev = events(&conn);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].0, "stopped");
        assert_eq!(ev[0].1, "warn");
        assert_eq!(ev[0].2, r#"{"scope":"all"}"#);
        assert_eq!(ev[0].3, r#"{"attempts":3,"reason":"human"}"#);
        // A second full stop is the same stop: it reuses the row and is not told again.
        act(&mut conn, &stop_req("all", None), 0, 6.0)
            .expect("handled")
            .expect("ok");
        assert_eq!(stops(&conn).len(), 1);
        assert_eq!(events(&conn).len(), 1);
    }

    #[test]
    fn partial_stops_check_their_target() {
        let (_d, mut conn) = db();
        add_offering(&conn, "claude-opus");
        let cases = [
            ("card", Some("c-00001"), Some("not_found")),
            ("card", None, Some("bad_request")),
            ("offering", Some("nope"), Some("not_found")),
            ("offering", None, Some("bad_request")),
            ("vendor", None, Some("bad_request")),
            ("galaxy", Some("x"), Some("bad_request")),
            ("vendor", Some("caf\u{e9}"), Some("bad_request")),
            ("vendor", Some(""), Some("bad_request")),
            ("vendor", Some("unknown-vendor"), Some("bad_request")),
            ("vendor", Some("Anthropic"), Some("bad_request")),
            ("offering", Some("claude-opus"), None),
            ("vendor", Some("openai"), None),
            ("vendor", Some("anthropic"), None),
            ("vendor", Some("google"), None),
        ];
        for (scope, target, want) in cases {
            let out = act(&mut conn, &stop_req(scope, target), 0, 7.0)
                .expect("handled")
                .expect("answered");
            match want {
                Some(code) => {
                    assert_eq!(out.status, ActionStatus::Rejected, "{scope} {target:?}");
                    assert_eq!(out.error.expect("error").code, code, "{scope} {target:?}");
                }
                None => assert_eq!(out.status, ActionStatus::Done, "{scope} {target:?}"),
            }
        }
        // Refused stops leave no row and use no event number.
        assert_eq!(
            stops(&conn),
            vec![
                ("offering".to_string(), Some("claude-opus".to_string())),
                ("vendor".to_string(), Some("openai".to_string())),
                ("vendor".to_string(), Some("anthropic".to_string())),
                ("vendor".to_string(), Some("google".to_string())),
            ]
        );
        let ev = events(&conn);
        assert_eq!(ev.len(), 4);
        assert_eq!(ev[0].2, r#"{"scope":"offering"}"#);
        assert_eq!(ev[0].3, r#"{"target":"claude-opus"}"#);
        let last: i64 = conn
            .query_row("SELECT last FROM id_counters WHERE kind = 'E'", [], |r| {
                r.get(0)
            })
            .expect("counter");
        assert_eq!(last, 4);
    }

    #[test]
    fn other_actions_are_not_handled() {
        let (_d, mut conn) = db();
        let req = request(ActionParams::Resume {
            scope: "all".into(),
            target: None,
        });
        assert_eq!(req.action, ActionKind::Resume);
        assert!(act(&mut conn, &req, 0, 1.0).is_none());
    }

    #[test]
    fn the_stop_file_is_created_once_private_and_never_through_a_link() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("stop_request");
        assert!(write_stop_file(&path, 1234.6).expect("write"));
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "stop 1235\n");
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!write_stop_file(&path, 9.0).expect("again"));
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "stop 1235\n");

        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), &link).expect("symlink");
        // O_EXCL refuses an existing name, a dangling link included.
        assert!(!write_stop_file(&link, 1.0).expect("link"));
        assert!(!dir.path().join("elsewhere").exists());
    }
}
