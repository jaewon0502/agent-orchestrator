# AGENTS.md: rules for coding agents working on this repository

This file is for the agents that help people develop orch (Codex, Claude Code, Gemini).
CONTRIBUTING.md (Korean) is the full version for people; when the two differ, CONTRIBUTING.md
and `.github/lanes.toml` win. orch itself treats an `AGENTS.md` in a target repository as a
protected file and hides it from agy workers (DESIGN.md §7.2, §9.3); that does not change
anything here.

## What this repository is

- orch: a resident manager program plus a terminal home screen that runs coding-agent CLIs on
  subscription logins (the person's own Claude login, Codex ChatGPT login homes, agy/Gemini
  login); a commander session (DESIGN.md §16) comes in a later release. It is a program, not a
  Claude Code skill.
- Language (owner decision 2026-12-09): all new code is Rust, tooling included
  (docs/DECISIONS_2026-12-09.md). Crate boundaries and dependency rules are in
  docs/RUST_ARCHITECTURE.md; the Cargo workspace is created in step 0-B
  (DESIGN.md §33). Do not add new features to the Python code.
- Team B owns the Rust engine port (b4: `orch-engine`, `orch-store` except migrations,
  `orch-mergeq` and its model, the Claude/agy adapters, Mock scenarios and coupling tests),
  the Ratatui TUI and screen chapters (b3), and the Codex adapter (b2). Team A retains
  default ownership (a2), including most of DESIGN.md. Python ownership is unchanged.
  Contract and shared files require a `c/` branch. See `.github/lanes.toml` and CONTRIBUTING.md.
- `src/orch/` (Python >= 3.12, standard library only) is the frozen reference implementation
  of P0/P1a: the answer key for behavior, deleted in a separate PR once the Rust version passes
  the same e2e scenarios. Do not add third-party imports under `src/`, and change it only to
  keep `./verify.sh` green. Existing Python tools (`scripts/lane_guard.py` and the checks
  `verify.sh` runs) stay until they need a change; then move them to `xtask` in Rust. A small
  security or correctness fix may go into the Python tool directly; record its port separately.
- Python checks, while `src/orch/` exists: `ruff check src tests scripts` (ruff 0.17.6; line
  length 110; rules E, F, W, I, B, UP) and `./verify.sh` (ruff plus `scripts/test_parallel.py`,
  pytest 9.2.0). Run the files you touched first: `python3 -m pytest -q tests/test_x.py`. Some
  tests bind Unix sockets, call `ps` and use process groups: if a test fails only inside your
  sandbox, say so instead of changing the test.
- Rust checks, once the workspace exists: `cargo fmt --check`, `cargo clippy -- -D warnings`,
  `cargo test`, and the `xtask` dependency-direction check.
- Docs are Korean (DESIGN.md, USAGE.md, README.md). Code comments, docstrings and commit
  messages are English.
- DESIGN.md §0 "enforce by code": a rule that code can check is checked by code (a test, a
  validator, a refusal), never left to an instruction, a model's judgment or someone's memory.

## Lanes: edit only your lane

1. Your branch names your team and lane: `a/<lane>/<topic>`, `b/<lane>/<topic>` or `c/<topic>`.
   If the branch has no such name, stop and ask the person which lane the work belongs to.
2. Before editing a file, check its owner:
   `python3 scripts/lane_guard.py owner <path>` (for a doc line: `DESIGN.md:<line>`).
3. Every commit you make stays inside your team's lanes, on every branch kind. Never edit the
   other team's files, even to fix a test your change broke: write the exact change under
   "Requests to other lanes" in the PR body; that team pushes it to your branch.
4. Shared (`infra`) and contract (`contract`) files change only on a `c/` branch. A `c/`
   branch does not open the other team's files: stubs of their modules are their commits.
   `Cargo.lock` and the root `Cargo.toml` are `infra`, so creating a crate or adding or removing
   a dependency is a `c/` change; on `a/` and `b/` branches `Cargo.lock` stays as it is.
5. A contract change adds a note `crates/orch-contract/changes/<yyyymmdd>-<topic>.md` whose
   first line is `kind: additive` or `kind: breaking`. Never edit an existing note. The guard's
   "enum members only on `a/` and `b/` branches" check reads Python only, so until it moves to
   `xtask` the Rust contract crates change only on a `c/` branch.
6. In DESIGN.md and USAGE.md, edit only the sections of your lanes (DESIGN.md §22.2, §23, §25
   and §26 are Team B's b3, §27 is shared and changes only on `c/`, the rest is mostly a2). Do not add, move or
   remove headings that would move existing lines to another section, and never add or remove
   `<!-- lane:... -->` markers (c/ only). A new heading is fine when everything under it is
   new text and it sits inside your own section, or its key is reserved for your lane.
7. A new file must match one of your lane's patterns in `.github/lanes.toml`; otherwise it
   falls to the default lane (a2) and the guard fails. Test file names are unique across
   `tests/`: consumer tests use `test_ca_*` (Team A) and `test_cb_*` (Team B).
8. Before pushing, run the guard locally:
   `python3 scripts/lane_guard.py check-pr --branch <branch> --base origin/main --author <login>`.

## Contract (Rust)

- Contract crates: `crates/orch-contract/**` (the screen-engine types of DESIGN.md §27, the
  pure reducer, the `orch status --json` schema), `crates/orch-harness/**` and
  `crates/orch-store/migrations/**`. They change only on a `c/` branch, with a note.
- A contract change PR also updates the Mock scenarios that show it and, if it changed, the
  `orch status --json` schema, and lands before the engine or TUI code that uses it
  (DESIGN.md §29).
- The TUI reads only the contract and the client (`orch-contract`, `orch-client`); the
  `xtask` dependency check enforces docs/RUST_ARCHITECTURE.md §5.

## Frozen contract (Python reference)

`src/orch/contract/**` (ports, `text.py` sanitizer, `harness.py`, `event_fields.py`),
`src/orch/model.py`, `types.py`, `events.py`, `ids.py`, `paths.py`, `human/protocol.py`,
`mcp/tools.py`, `store/db.py`, `adapters/registry.py`, `commander/__init__.py`.

- Contract modules hold Protocols, dataclasses, enums and `"module:attr"` strings only; they
  never import lane modules.
- New problem codes go in your lane's code module (`commander/codes.py`,
  `adapters/codex_codes.py`, ...), not in a shared file.
- A new `events.Kind` needs an entry in `src/orch/contract/event_fields.py` in the same PR.
- DB: never edit `store/db.py` from a lane branch; open a schema request (DDL, which lane reads
  and writes it, why). Until P1B-08, a1's internal P1b tables live in `store/schema_p1b.py`.
  Only the manager main thread writes; view tools read on a read-only connection.
- The MCP tool schemas in `mcp/tools.py` are the commander's cached prompt prefix (§16.2), and
  `ToolSpec.untrusted` is the only list of tools that return worker text.
- Untrusted text goes through `orch.contract.text` (one sanitizer for briefings, events and
  view replies). Screens take actions and targets only from contract row fields, never from
  free text.

## Tests

- Tests use fakes (`tests/fakes/`, `tests/cli_fakes.py`; fake CLIs in Rust) and an injected
  clock. Never call a real `claude`, `codex` or `agy` from a test.
- Rust: TUI tests use the Mock engine and contract types only. Team B (b4) tests the real
  engine with fake CLIs in `crates/orch/tests/coupling*.rs` and `crates/orch/tests/coupling/**`.
  Include coupling tests with the feature they cover. If the feature also adds or changes
  `crates/orch/tests/e2e*`, use a `c/` branch for that PR because those files are shared infra.
- Rust: Team B (b4) updates Mock scenarios (`crates/orch-mock/scenarios/`) in the same PR
  as the engine behaviour they show. The Mock engine implementation stays shared.
- Rust: screen snapshots (`insta` `.snap` files in `orch-tui`) are Team B's. Only Team B
  accepts a changed snapshot. CI never writes snapshots (`INSTA_UPDATE=no`); never commit a
  `.snap.new`. If your change alters a snapshot, say which test and why under "Requests to
  other lanes".
- Rust has no `needs`/`READY`: a test for code that has not landed lands with that code. Never
  `#[ignore]` or skip another team's test; ask that team to fix it.
- Python reference: put tests for your code in your lane's test files. Test the other team's code only in
  `tests/contract/team_a/` (Team A), `tests/contract/team_b/` (Team B) and `tests/e2e/`,
  through the frozen interfaces. The guard fails a lane test that imports the other team's
  module or test helper (except the SPI helpers listed in `cross_import_ok`).
- Python reference: a test aimed at code that has not landed yet uses
  `@pytest.mark.needs("module:feature")`.
  It skips while the feature is declared in that module's `FEATURES` but not in `READY`, and
  runs once the owning lane adds it to `READY`. Do not use `importorskip` or
  `xfail(strict=True)` as a placeholder, never skip or xfail the other team's tests, and never
  remove an id from `READY` or `FEATURES` (the guard refuses it).
- Assert on catalog keys, `TodoKind` and `Op` ids, not on Korean screen text (only b3's own
  wording tests read the text).
- Markers: `macos` (skipped on Linux), `linux`, `slow`, `docker` (`ORCH_DOCKER_TESTS=1`),
  `needs`.

## Money, accounts and secrets

- Never run a paid check. `orch-p0 checks run --kind paid --confirm-paid-tests` is typed by
  the person, on their own account, in their own terminal. Do not type it, script it or pass
  the confirmation for them.
- Team A runs Claude paid checks; Team B runs Codex paid checks; agy paid checks run on the
  account of whoever types them.
- Never print, log or commit a token, a setup-token, `auth.json`, a keychain value or a login
  home. Recorded fixtures are committed only after `orch-p0 fixtures redact`. Output of
  `codex login status` or a home listing is redacted (email, account id, `/Users/<name>`)
  before it goes into a PR.
- Do not copy login homes (`/login` files, agy or Codex homes) between machines or accounts.

## Pull requests

- Fill every section of `.github/pull_request_template.md`. The approving review records the
  reviewing tool and model, the findings and what changed (a different vendor than the
  author's: Team A reviews with Claude, Team B with Codex, Gemini as second opinion).
- One lane per PR when you can. Keep a contract change in its own small `c/` PR.
- Commit messages: imperative English subject, body says why. Follow the attribution lines
  the person's tool settings ask for.

## Priorities (owner decisions 2026-12-08, updated 2026-12-09)

1. The first Rust release: one goal goes from plan to a `main` merge with real CLIs, plus the
   v5 screens it needs (docs/DECISIONS_2026-12-09.md section 4). The commander (DESIGN.md §14
   P1b) and remote hosts (P1c) come in the next release.
2. All three logins in scope: Claude, Codex (ChatGPT login homes, Team B, because paid tests
   run only on your own account), Gemini (agy login).
3. UI/UX of the human surfaces is a real lane (b3) with walkthrough tests and wording review.
4. Ease of use (one-line install, setup automation, a Claude Code skill front-end) comes after
   the first Rust release. The distribution method is decided later.
5. Isolation: quality isolation stays, security isolation goes (docs/DECISIONS_2026-12-09.md
   section 2, applied to DESIGN.md). The Python reference still has the removed security
   isolation; the Rust version follows DESIGN.md. Pre-decision texts are in docs/archive/.
