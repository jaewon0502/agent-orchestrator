//! SQLite schema, append-only migrations and queries. Only the manager writes; `orch status`
//! opens the database read-only. The migrations under `migrations/` are contract files.
