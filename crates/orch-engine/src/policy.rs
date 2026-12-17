//! The control files: what the person edits under the control folder and an apply copies
//! into a policy snapshot (DESIGN §4.1, §4.2, §19; port of the v4 reference
//! `src/orch/control/`).
//!
//! [`schema`] reads and checks the files' contents (PORTING.md R8) and `policy.toml`;
//! [`routes`] reads `aliases.toml` and `routes.toml` and resolves the offerings; [`hosts`]
//! reads `hosts.toml`; [`control`] checks the whole bundle; [`snapshot`] hashes and diffs it;
//! [`init`] writes the templates of a new control folder; [`edit`] changes one value of a file.

pub mod control;
pub mod edit;
pub mod hosts;
pub mod init;
pub mod routes;
pub mod schema;
pub mod snapshot;
