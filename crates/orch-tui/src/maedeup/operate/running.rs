//! Screen 4: a running goal, its holds and what the person can do (DESIGN.md §25.5).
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
    stage: |_| T::Running,
    draw: |_, _| None,
    keys: |_| T::KeysRead,
    key: |_, _| Step::Nothing,
    write: |_, _, _| None,
};
