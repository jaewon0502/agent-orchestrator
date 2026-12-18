//! The control files: what the person edits under the control folder and an apply copies
//! into a policy snapshot (DESIGN §4.1, §4.2, §19; port of the v4 reference
//! `src/orch/control/`).
//!
//! [`schema`] reads and checks the files' contents (PORTING.md R8).

pub mod schema;
