//! Screen 5: the finished goal's briefing, evidence, landing and undo (DESIGN.md §25.6).
use super::{
    T,
    page::{Module, Step},
};
use serde_json::Value;

/// No goal has this page yet.
pub(super) static PAGE: Module = Module {
    claims: |_| None,
    answers: |_, _| false,
    content: |_| Value::Null,
    rows: |_| 0,
    query: |_| None,
    stage: |_| T::Finish,
    draw: |_, _| None,
    keys: |_| T::KeysRead,
    key: |_, _| Step::Nothing,
    write: |_, _, _| None,
};
