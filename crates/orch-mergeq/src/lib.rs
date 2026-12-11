//! The merge queue's two-phase record (COMMITTING, then the `update-ref` compare-and-swap,
//! then MERGED) and crash recovery, as a state machine without input or output.
//!
//! Standard library only: no files, processes, clock or git (docs/RUST_ARCHITECTURE.md §5
//! rule 3). The engine and `orch-mergeq-model` drive the same code.
