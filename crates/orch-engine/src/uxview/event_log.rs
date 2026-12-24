//! The query `events` (DESIGN.md §27.10 `EventPage`): the event log, a page at a time.

use orch_contract::ids::parse_id;
use orch_contract::{DisplayText, EventPage, EventRow, Level, TargetRef, TextOrigin};
use orch_store::read::{self, EventFilter};
use orch_store::{Connection, StoreError};
use serde_json::Value;

use crate::events::{ID_SUBJECTS, NAME_SUBJECTS};
use crate::manager::codec::enum_from;
use crate::redact::redact;

/// The latest `limit` events that `filter` lets through.
pub(crate) fn page(
    conn: &Connection,
    filter: EventFilter<'_>,
    limit: usize,
) -> Result<EventPage, StoreError> {
    let mut events = read::events_before(conn, filter, limit + 1)?;
    let more = events.len() > limit;
    if more {
        events.remove(0);
    }
    Ok(EventPage {
        before: events.first().filter(|_| more).map(|e| e.n),
        rows: events.into_iter().map(row).collect(),
    })
}

fn row(e: read::EventRow) -> EventRow {
    let subject = |key: &str| e.subject_ids[key].as_str();
    let targets = ID_SUBJECTS
        .iter()
        .filter_map(|(key, _)| {
            let id = subject(key)?;
            TargetRef::new(parse_id(id, None).ok()?.0, id).ok()
        })
        .collect();
    let about: Vec<&str> = ["card", "attempt", "merge"]
        .iter()
        .filter_map(|key| subject(key))
        .collect();
    let mut facts: Vec<String> = NAME_SUBJECTS
        .iter()
        .filter_map(|key| Some(format!("{key}: {}", subject(key)?)))
        .collect();
    for (key, value) in e.payload.as_object().into_iter().flatten() {
        match value {
            Value::Null => {}
            Value::String(text) => facts.push(format!("{key}: {text}")),
            other => facts.push(format!("{key}: {other}")),
        }
    }
    let mut line = about.join(" ");
    if !line.is_empty() && !facts.is_empty() {
        line.push_str(": ");
    }
    line.push_str(&facts.join(", "));
    // Some facts are the words of a worker or a judge, and nothing here tells which.
    let words: Vec<String> = redact(&line)
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let line = DisplayText::new(words.join(" "), TextOrigin::Worker);
    EventRow {
        n: e.n,
        at: e.ts,
        kind: e.kind,
        level: enum_from(&e.level).unwrap_or(Level::Info),
        targets,
        text: DisplayText {
            truncated: line.text.chars().count() > EventRow::TEXT_MAX_CHARS,
            text: line.text.chars().take(EventRow::TEXT_MAX_CHARS).collect(),
            ..line
        },
    }
}
