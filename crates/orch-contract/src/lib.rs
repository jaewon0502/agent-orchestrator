//! The contract between the screens and the engine (DESIGN.md §27): the types both sides
//! exchange (`Snapshot`, `UxEvent`, `ActionRequest`, `TodoKind`, `DisplayText`, ...), the pure
//! reducer `reduce`, the pure helper `derive_limit_row` and the shape and JSON Schema of
//! `orch status --json`.
//!
//! Contract lane: changes only on a `c/` branch, each with a note under `changes/`. Depends on
//! no other orch crate; external crates are serde and serde_json only (schemars behind the
//! `schema` feature, which only xtask turns on). docs/RUST_ARCHITECTURE.md §5 rule 2.
