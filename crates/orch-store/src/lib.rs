//! SQLite schema, append-only migrations and queries. Only the manager writes; `orch status`
//! opens the database read-only. The migrations under `migrations/` are contract files.
//!
//! Ported from the Python reference `src/orch/store/` (crates/orch-engine/PORTING.md S1):
//! opening the database, applying migrations, the read queries the human socket and
//! `orch status` need, and the writes of a stop or pause (S2a), and the writes of the manager loop (S5a,
//! [`work`]), and what `orch policy apply` records (S5b, [`policy`]).

pub mod canon;
pub mod db;
pub mod error;
pub mod gates;
pub mod notices;
pub mod policy;
pub mod read;
pub mod routes;
pub mod slop;
pub mod v4;
pub mod work;
pub mod write;

pub use db::{
    MIN_READ_VERSION, MigrateOutcome, SCHEMA_VERSION, migrate, migrate_to, migrate_with_report,
    open, open_read_only, user_version, write,
};
pub use error::StoreError;
pub use rusqlite::{Connection, Transaction};
