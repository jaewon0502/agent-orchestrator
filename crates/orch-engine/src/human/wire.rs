//! Lines on the human socket (DESIGN.md §27.12; transport of the v4 reference
//! `src/orch/human/protocol.py`).
//!
//! One JSON object per line, UTF-8, at most [`MAX_MESSAGE_BYTES`] including the newline.
//! A key given twice is refused (NaN and Infinity are not JSON and are refused by the parser).
//!
//! Request:
//!
//! ```text
//! {"v": 1, "id": "<client id>", "op": "ux_hello" | "ux_query" | "ux_act" | "ux_subscribe"
//!   | "ux_lease", "args": {...}}
//! ```
//!
//! Response and stream lines:
//!
//! ```text
//! {"v": 1, "id": "<same id>", "ok": true, "result": {...}}
//! {"v": 1, "id": "<same id>", "ok": false, "error": {"code": "...", "message": MessageRef}}
//! {"v": 1, "stream": "ux", "event": UxEvent}
//! ```
//!
//! A request that cannot be read is answered with id `"-"`. The error's `message` is a
//! message key and its arguments, never a sentence (refactor rule R5): the screens word it.
//! Each key takes a fixed set of arguments (`MessageKey::args`, DESIGN.md §27.12), and every
//! `error.*` key takes none, so the message is the key alone.

use std::collections::BTreeMap;
use std::fmt;

use orch_contract::{MessageKey, MessageRef, UxEvent};
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value, json};

/// The protocol's version (`v`).
pub const PROTOCOL_VERSION: i64 = 1;
/// The longest line, newline included: 256 KiB.
pub const MAX_MESSAGE_BYTES: usize = 256 * 1024;
/// The id of an answer to a request that could not be read.
pub const UNKNOWN_ID: &str = "-";
const ID_MAX: usize = 64;

/// The ops of the v5 human socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UxOp {
    /// Contract versions and what this terminal may do.
    Hello,
    /// A read-only query (`orch_contract::QUERIES`).
    Query,
    /// One action (`ActionRequest` in, `ActionResponse` out).
    Act,
    /// Turns the connection into an event stream, optionally holding the lease.
    Subscribe,
    /// Renews the lease on a subscribed connection.
    Lease,
}

impl UxOp {
    pub const ALL: [Self; 5] = [
        Self::Hello,
        Self::Query,
        Self::Act,
        Self::Subscribe,
        Self::Lease,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hello => "ux_hello",
            Self::Query => "ux_query",
            Self::Act => "ux_act",
            Self::Subscribe => "ux_subscribe",
            Self::Lease => "ux_lease",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|op| op.as_str() == s)
    }
}

/// Error codes on the wire (the v4 reference's `ErrorCode` that the v5 socket still uses).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    BadRequest,
    BadVersion,
    TooLarge,
    /// The peer check refused the connection.
    Denied,
    /// No controlling terminal (or not verified up to pid 1): hello and the snapshot only.
    ReadOnly,
    /// A terminal inside an agent host app: hello, the snapshot, the stream and `stop` only.
    StopOnly,
    NotFound,
    Conflict,
    Refused,
    Busy,
    Internal,
}

impl ErrorCode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BadRequest => "bad_request",
            Self::BadVersion => "bad_version",
            Self::TooLarge => "too_large",
            Self::Denied => "denied",
            Self::ReadOnly => "readonly",
            Self::StopOnly => "stop_only",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::Refused => "refused",
            Self::Busy => "busy",
            Self::Internal => "internal",
        }
    }

    /// The message key the screens word this code with.
    #[must_use]
    pub const fn key(self) -> MessageKey {
        match self {
            Self::BadRequest => MessageKey::ErrorBadRequest,
            Self::BadVersion => MessageKey::ErrorBadVersion,
            Self::TooLarge => MessageKey::ErrorTooLarge,
            Self::Denied => MessageKey::ErrorDenied,
            Self::ReadOnly => MessageKey::ErrorReadonly,
            Self::StopOnly => MessageKey::ErrorStopOnly,
            Self::NotFound => MessageKey::ErrorNotFound,
            Self::Conflict => MessageKey::ErrorConflict,
            Self::Refused => MessageKey::ErrorRefused,
            Self::Busy => MessageKey::ErrorBusy,
            Self::Internal => MessageKey::ErrorInternal,
        }
    }
}

/// An error answer: a code and the message the screens show.
#[derive(Clone, Debug, PartialEq)]
pub struct WireError {
    pub code: ErrorCode,
    pub message: MessageRef,
}

impl WireError {
    /// `code` with its own message key and no arguments, the fixed set of every `error.*` key.
    #[must_use]
    pub fn new(code: ErrorCode) -> Self {
        Self {
            code,
            message: MessageRef {
                key: code.key(),
                args: BTreeMap::new(),
                text_args: BTreeMap::new(),
            },
        }
    }
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code.as_str())
    }
}

impl std::error::Error for WireError {}

/// A request read off the socket.
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub id: String,
    pub op: UxOp,
    pub args: Map<String, Value>,
}

/// A JSON value parsed refusing a key given twice at any depth.
struct StrictValue(Value);

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(StrictVisitor).map(StrictValue)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::from(v))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(Value::from(v))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        serde_json::Number::from_f64(v)
            .map(Value::Number)
            .ok_or_else(|| E::custom("not a finite number"))
    }

    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_string()))
    }

    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut out = Vec::new();
        while let Some(StrictValue(v)) = seq.next_element()? {
            out.push(v);
        }
        Ok(Value::Array(out))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some(k) = map.next_key::<String>()? {
            let StrictValue(v) = map.next_value()?;
            if out.insert(k.clone(), v).is_some() {
                return Err(de::Error::custom(format!("duplicate key {k:?}")));
            }
        }
        Ok(Value::Object(out))
    }
}

/// Parses one JSON document strictly (no key twice; only finite numbers).
///
/// # Errors
/// Anything that is not such a document.
pub fn parse_strict(bytes: &[u8]) -> Result<Value, serde_json::Error> {
    serde_json::from_slice::<StrictValue>(bytes).map(|StrictValue(v)| v)
}

fn is_id(s: &str) -> bool {
    (1..=ID_MAX).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

/// Reads one request line (its newline included or not).
///
/// # Errors
/// `too_large` over [`MAX_MESSAGE_BYTES`], `bad_version` for a `v` other than the integer 1,
/// `bad_request` for anything else that does not follow the protocol.
pub fn decode_request(line: &[u8]) -> Result<Request, WireError> {
    if line.len() > MAX_MESSAGE_BYTES {
        return Err(WireError::new(ErrorCode::TooLarge));
    }
    let bad = || WireError::new(ErrorCode::BadRequest);
    let text = std::str::from_utf8(line).map_err(|_| bad())?;
    let Value::Object(mut obj) = parse_strict(text.as_bytes()).map_err(|_| bad())? else {
        return Err(bad());
    };
    if obj
        .keys()
        .any(|k| !matches!(k.as_str(), "v" | "id" | "op" | "args"))
    {
        return Err(bad());
    }
    // `v` must be the integer 1: not 1.0, not true.
    if !obj
        .get("v")
        .is_some_and(|v| v.as_i64() == Some(PROTOCOL_VERSION) && !v.is_f64())
    {
        return Err(WireError::new(ErrorCode::BadVersion));
    }
    let id = match obj.remove("id") {
        Some(Value::String(s)) if is_id(&s) => s,
        _ => return Err(bad()),
    };
    let op = match obj.get("op") {
        Some(Value::String(s)) => UxOp::parse(s).ok_or_else(bad)?,
        _ => return Err(bad()),
    };
    let args = match obj.remove("args") {
        None => Map::new(),
        Some(Value::Object(m)) => m,
        Some(_) => return Err(bad()),
    };
    Ok(Request { id, op, args })
}

fn line_of(obj: &Value) -> Result<Vec<u8>, WireError> {
    let mut data = serde_json::to_vec(obj).map_err(|_| WireError::new(ErrorCode::Internal))?;
    data.push(b'\n');
    if data.len() > MAX_MESSAGE_BYTES {
        return Err(WireError::new(ErrorCode::TooLarge));
    }
    Ok(data)
}

/// A success line.
///
/// # Errors
/// `too_large` when the line would pass [`MAX_MESSAGE_BYTES`].
pub fn ok_line(id: &str, result: Value) -> Result<Vec<u8>, WireError> {
    line_of(&json!({"v": PROTOCOL_VERSION, "id": id, "ok": true, "result": result}))
}

/// An error line. Always fits: a message key and short arguments.
#[must_use]
pub fn error_line(id: &str, err: &WireError) -> Vec<u8> {
    let obj = json!({
        "v": PROTOCOL_VERSION, "id": id, "ok": false,
        "error": {"code": err.code.as_str(), "message": err.message},
    });
    line_of(&obj).unwrap_or_else(|_| {
        let fallback = WireError::new(ErrorCode::Internal);
        let obj = json!({
            "v": PROTOCOL_VERSION, "id": UNKNOWN_ID, "ok": false,
            "error": {"code": fallback.code.as_str(), "message": fallback.message},
        });
        line_of(&obj).expect("a bare internal error fits")
    })
}

/// A stream line carrying one event.
///
/// # Errors
/// `too_large` when the line would pass [`MAX_MESSAGE_BYTES`]; `internal` for a value JSON
/// cannot hold (a non-finite time).
pub fn stream_line(event: &UxEvent) -> Result<Vec<u8>, WireError> {
    let ev = serde_json::to_value(event).map_err(|_| WireError::new(ErrorCode::Internal))?;
    line_of(&json!({"v": PROTOCOL_VERSION, "stream": "ux", "event": ev}))
}

#[cfg(test)]
mod tests {
    use super::*;

    // The code of a refused line, whose message is the code's key alone.
    #[track_caller]
    fn code(line: &str) -> ErrorCode {
        let error = decode_request(line.as_bytes()).unwrap_err();
        let m = &error.message;
        assert_eq!(m.key, error.code.key(), "{line}");
        assert!(m.args.is_empty() && m.text_args.is_empty(), "{line}: {m:?}");
        error.code
    }

    #[test]
    fn reads_a_request() {
        let r = decode_request(br#"{"v":1,"id":"a-1","op":"ux_query","args":{"name":"snapshot"}}"#)
            .unwrap();
        assert_eq!(r.id, "a-1");
        assert_eq!(r.op, UxOp::Query);
        assert_eq!(r.args["name"], "snapshot");
        let r = decode_request(b"{\"v\":1,\"id\":\"x\",\"op\":\"ux_lease\"}\n").unwrap();
        assert!(r.args.is_empty());
    }

    #[test]
    fn refuses_what_breaks_the_protocol() {
        use ErrorCode::{BadRequest, BadVersion, TooLarge};
        for (line, want) in [
            (r#"{"v":1,"id":"a","op":"ux_hello","v":1}"#, BadRequest),
            (
                r#"{"v":1,"id":"a","op":"ux_hello","args":{"k":1,"k":2}}"#,
                BadRequest,
            ),
            (
                r#"{"v":1,"id":"a","op":"ux_hello","args":{"k":[{"a":1,"a":1}]}}"#,
                BadRequest,
            ),
            (
                r#"{"v":1,"id":"a","op":"ux_hello","args":{"x":NaN}}"#,
                BadRequest,
            ),
            (
                r#"{"v":1,"id":"a","op":"ux_hello","args":{"x":1e999}}"#,
                BadRequest,
            ),
            (r#"{"v":1,"id":"a","op":"status"}"#, BadRequest),
            (r#"{"v":1,"id":"a b","op":"ux_hello"}"#, BadRequest),
            (r#"{"v":1,"id":"","op":"ux_hello"}"#, BadRequest),
            (r#"{"v":1,"id":7,"op":"ux_hello"}"#, BadRequest),
            (r#"{"v":1,"id":"a","op":"ux_hello","args":[]}"#, BadRequest),
            (
                r#"{"v":1,"id":"a","op":"ux_hello","confirm":{}}"#,
                BadRequest,
            ),
            (r#"[1]"#, BadRequest),
            (r#"{"v":2,"id":"a","op":"ux_hello"}"#, BadVersion),
            (r#"{"v":1.0,"id":"a","op":"ux_hello"}"#, BadVersion),
            (r#"{"v":true,"id":"a","op":"ux_hello"}"#, BadVersion),
            (r#"{"id":"a","op":"ux_hello"}"#, BadVersion),
        ] {
            assert_eq!(code(line), want, "{line}");
        }
        assert_eq!(
            decode_request(b"{\"v\":1,\"id\":\"a\",\"op\":\"ux_hello\",\"x\":\"\xff\"}")
                .unwrap_err()
                .code,
            BadRequest
        );
        let long = format!(r#"{{"v":1,"id":"{}","op":"ux_hello"}}"#, "a".repeat(65));
        assert_eq!(code(&long), BadRequest);
        let huge = format!(r#"{{"pad":"{}"}}"#, "a".repeat(MAX_MESSAGE_BYTES));
        assert_eq!(code(&huge), TooLarge);
    }

    #[test]
    fn writes_lines() {
        let line = ok_line("a", json!({"n": 1})).unwrap();
        assert_eq!(
            line,
            b"{\"id\":\"a\",\"ok\":true,\"result\":{\"n\":1},\"v\":1}\n"
        );
        let line = error_line("-", &WireError::new(ErrorCode::BadRequest));
        let v: Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(v["error"]["code"], "bad_request");
        assert_eq!(v["error"]["message"]["key"], "error.bad_request");
        assert_eq!(v["error"]["message"]["args"], json!({}));
        assert_eq!(v["error"]["message"]["text_args"], json!({}));
        let big = "x".repeat(MAX_MESSAGE_BYTES);
        assert_eq!(
            ok_line("a", json!({ "s": big })).unwrap_err().code,
            ErrorCode::TooLarge
        );
    }

    /// The engine sends exactly a key's fixed arguments (DESIGN.md §27.12), as the Mock's
    /// scenario check demands; this fails if the contract gives an `error.*` key some.
    #[test]
    fn error_messages_carry_exactly_their_keys_arguments() {
        use ErrorCode::{
            BadRequest, BadVersion, Busy, Conflict, Denied, Internal, NotFound, ReadOnly, Refused,
            StopOnly, TooLarge,
        };
        for code in [
            BadRequest, BadVersion, TooLarge, Denied, ReadOnly, StopOnly, NotFound, Conflict,
            Refused, Busy, Internal,
        ] {
            let (m, key) = (WireError::new(code).message, code.key());
            let args: Vec<&str> = m.args.keys().map(String::as_str).collect();
            let text: Vec<&str> = m.text_args.keys().map(String::as_str).collect();
            assert_eq!(
                (args.as_slice(), text.as_slice()),
                (key.args(), key.text_args()),
                "{key:?}"
            );
        }
    }
}
