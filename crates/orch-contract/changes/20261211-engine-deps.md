kind: additive

Engine port step S0a (`c/engine-deps`, crates/orch-engine/PORTING.md §2, §5). Two parts, no
type or behaviour change:

1. The external crates the engine side will use are declared once in the workspace and in
   `orch-store` (with `libc`, to create the DB file `O_NOFOLLOW` with mode 0600), `orch-engine`, `orch-harness` and the two Team A adapters, so that the a2
   branches that fill those crates leave `Cargo.lock` as it is: `rusqlite` (bundled SQLite),
   `toml`, `regex`, `libc`, `sha2`, `quick-xml`, `unicode-normalization`, `tar`, `tempfile`.
   No async runtime. `orch-contract` and `orch-client` gain no new dependency.
2. The DB schema versions 1 to 3 of the Python reference (`src/orch/store/db.py`
   `MIGRATIONS`) are copied as they are to `crates/orch-store/migrations/V1.sql` to
   `V3.sql`. Version `n` turns `PRAGMA user_version` `n - 1` into `n`, as in the Python
   reference, so a P1a database stays readable. V4 (DESIGN.md §32.1) comes in its own c/
   change before the S5b code that uses it.
