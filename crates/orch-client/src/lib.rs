//! Client side of the human socket protocol: the `EngineClient` trait, and the paths of
//! `orch stop` and `orch status` (which open the store read-only when no manager runs). These
//! paths call neither the TUI nor the engine (docs/RUST_ARCHITECTURE.md §4).
