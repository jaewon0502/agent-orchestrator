# Contract-first plan: C0 guardrails, C1 commander contract, C2 harness registry

> **On hold (2026-12-09):** this plan assumes the Python code base (`src/orch/`, AST checks,
> Python stub files). All new code is now Rust (docs/DECISIONS_2026-12-09.md), and the
> commander (P1b) is outside the first Rust release. When P1b starts, rewrite this plan per
> crate following docs/RUST_ARCHITECTURE.md. Until then it is a record, not a plan to follow.

Shared and contract files change only on `c/` branches, and every commit on any branch stays
inside its author's lanes (`scripts/lane_guard.py`). So a `c/` PR that needs the other team's
stub files gets them as that team's commits on the same branch: C1 is co-authored, and Team
B's stub commits are the first real cross-check. After C1 the contract is frozen: a change
adds a note `src/orch/contract/changes/<yyyymmdd>-<topic>.md` whose first line is
`kind: additive` or `kind: breaking`; `CONTRACT_VERSION` is derived from the notes (major =
breaking notes, minor = additive notes since the last breaking one), so parallel `c/` PRs
never conflict on a version line. Notes are never edited. On `a/` and `b/` branches a frozen
file may only gain enum members, with an additive note (the guard checks the AST).

## Order

0. **A-RUN-0**: merge the owner's in-flight `fix/first-run-blockers` (all lane a2; a guard
   dry run of that change as `a/a2/first-run-blockers` gives 0 violations).
1. **Invite Team B** as a collaborator (so it can review C0), then **C0** (`c/guardrails`,
   Team A writes, Team B reviews). Then turn on the ruleset (README of the owner steps).
2. **S0 spike** (Team A, day 0-1, free if possible): (a) the lease fd (`ORCH_LEASE_FD`)
   survives into the MCP child that claude and agy spawn; (b) one real MCP handshake and
   tool call recorded with `mcp-stub --record`, redacted, for `tests/fixtures/contract/mcp/`.
   If no free command spawns the MCP server, it is one named paid check typed by the owner.
3. **C1** (`c/p1b-contract`, P1B-00): Team A writes the contract and the a-lane parts; Team B
   pushes the b1/b3 stubs and its own test edits to the same branch; Team B approves.
4. **C2** (`c/harness-registry`): Team B writes it (it has the Codex facts), Team A pushes the
   ADR commit (DESIGN §0, nano-scope) and approves. Independent of C1: the two touch the same
   file only in `human/protocol.py` (C1 adds Ops, C2 changes the VENDORS import); whichever
   merges second rebases.
5. **HX1** (`a/a2/harness-readers`, Team A, right after C2) and **HX2** (`a/a2/harness-login`,
   after P1B-04): the a2 readers loop over the registry. Codex behaviour then lives only in b2
   files.
6. Later contract changes: small `c/` PRs from either team; additive enum members also from
   lane branches.

---

## C0: guardrails (`c/guardrails`, about half a day)

| File | Content |
|---|---|
| `.github/workflows/guard.yml` | `lane-guard` on `pull_request_target` only, for PRs into main (types opened, synchronize, reopened, ready_for_review, edited; no `if:`): main's script and map, PR head fetched by the event's SHA and read as data, no secrets |
| `.github/workflows/ci.yml` | `lint`, `test` (ubuntu 3.12, ubuntu 3.x, macOS 3.x) on pull_request/push/dispatch with no event-switched required job; Python tools from the hashed `.github/requirements-ci.txt`; advisory `docker` (repo variable `ORCH_R2_IMAGE`) and `lane-guard (stacked, advisory)` (the `ux` job was deleted: nothing under `tests/ux` to run) |
| `.github/lanes.toml` | lanes contract, infra, a1, a2, b1, b2, b3; real logins replace `TEAM_A_LOGIN`/`TEAM_B_LOGIN` before merge; emails only GitHub no-reply addresses (the guard refuses others) |
| `.github/CODEOWNERS` | generated (`python3 scripts/lane_guard.py codeowners`) |
| `.github/lane-cross-imports.txt` | 3 grandfathered pairs (a2 input-box tests importing `human/wordtable.py`); read from base and PR, only shrinks |
| `.github/pull_request_template.md` | lane, contract impact, verification, requests to other lanes, cross-vendor review |
| `scripts/lane_guard.py`, `tests/test_lane_guard.py` | stdlib guard and 52 tests |
| `AGENTS.md`, `GEMINI.md` (`@AGENTS.md`), `CLAUDE.md` (`@AGENTS.md`), `CONTRIBUTING.md` | rules for agents and people |
| `verify.sh` | fails early on Python < 3.12; warns when ruff/pytest differ from the CI pins |
| `tests/conftest.py` | markers `ux` (skipped unless `ORCH_UX_TESTS=1`) and `needs` (readiness hook, below); pyproject markers list |
| `src/orch/contract/__init__.py`, `src/orch/contract/changes/` | `CONTRACT_VERSION` derived from the notes (no notes: `0.0`) |
| `tests/test_docs_consistency.py` (a2 commit) | `PUBLIC_DOCS` += CONTRIBUTING.md, AGENTS.md, GEMINI.md |
| `README.md` "문서 안내" (a2 commit) | one line pointing to CONTRIBUTING.md |

The readiness hook (replaces `pytest.importorskip`, which would never skip once C1's stubs
exist):

```python
# tests/conftest.py (infra). A lane module declares FEATURES (ids it will provide) and READY
# (ids it provides now). @pytest.mark.needs("orch.commander.link:peer") skips while the id is
# declared but not ready, fails if the module or id is unknown, and runs once it is READY.
# The owning lane adds the id to READY in the PR that makes the other team's tests pass. The
# guard refuses any PR that removes an id from READY or FEATURES. ORCH_REQUIRE_READY=1 turns
# every needs() skip into a failure (the P1b completion run). Probed with pytest 9.2.0:
# ready -> runs, declared -> skipped with the reason, undeclared -> setup error.
def pytest_runtest_setup(item):
    for mark in item.iter_markers("needs"):
        for spec in mark.args:
            module, _, feature = spec.partition(":")
            mod = importlib.import_module(module)            # unknown module: error
            if feature not in getattr(mod, "FEATURES", ()):
                pytest.fail(f"{spec}: not declared in {module}.FEATURES", pytrace=False)
            if feature not in getattr(mod, "READY", ()):
                if os.environ.get("ORCH_REQUIRE_READY") == "1":
                    pytest.fail(f"{spec}: still not READY", pytrace=False)
                pytest.skip(f"needs {spec} (declared, not ready yet)")
```

Acceptance:
- `lint` and the three `test` jobs green on the C0 PR (its own `lane-guard` does not exist yet;
  Team B's review covers it). Before making the ubuntu jobs required, the owner runs one
  `workflow_dispatch` on a throwaway branch; a Linux-only failure is marked `macos` in C0 or
  the ubuntu job stays advisory until fixed.
- After merge, smoke PRs: `b/b3/guard-smoke` editing `src/orch/router.py` fails `lane-guard`;
  the same edit on `a/a2/guard-smoke` passes; a `c/guard-smoke` commit by Team A editing a b3
  file fails. Close all three.
- `python3 scripts/lane_guard.py audit` attached (today: 563 files; contract 12, infra 15,
  a1 10, a2 523, b1 0, b2 0, b3 3; reserved DESIGN sections 4.8, 6.5, 18.2).
- Team B runs `./verify.sh` on its Mac (plain terminal) and posts the summary.

---

## C1: commander contract (`c/p1b-contract`, P1B-00, first `kind: breaking` note: 1.0)

Rule: declarations, stubs, wiring and pin tests; no behaviour change for P1a. Review against a
"semantics unchanged" checklist, not "no assertion edited". Freeze only what crosses teams.

### What it contains

| Part | File | Content |
|---|---|---|
| a. DB, frozen | `store/db.py` | `_V4`: only what crosses teams: `commander_leases` (scope, generation, token_hash, pid, pgid, offering_id, tainted, state, started_at, ended_reason), the columns of `commander_actions` that views and screens read (id, prev_hash, hash, tool, reason_code, target_id, stage, reject_code, status, execute_at, undo_until, tainted), `inbox` (targets, generation, kind, tainted_origin), SE4 `actions` window (request_hash, status, signature), commander-stopped flag. A pin test stores the sha256 of every migration's DDL: append-only |
| DB, draft | `store/schema_p1b.py` (a1) | a1-internal P1b tables (budget counters, TTL effects, lineage commander lock, ledger internals, idempotency keys) as a draft migration a1 may change until P1B-08. `db.py` records its DDL hash; on a mismatch it drops and recreates only the draft tables (empty until P1b ships); `start_commander` refuses while the schema is draft. P1B-08 is a `c/` PR that moves it into `db.py` as `_V5` and pins it |
| b. enums | `model.py` | `ReasonCode` (§16.4 step 6), `RejectCode`, `RejectStage` (steps 1-13), `CommanderActionStatus`, `LeaseState`, `InboxState`, `InboxSender`, `SE4ActionStatus`, new `NoticeKind`s, `StopScope` moved here (`protocol.STOP_SCOPES` derived from it, `store/repo.py` imports it). No `RoleName.COMMAND`: commander routes stay in `cfg.commander_routes` (keys `command`, `command_idle`) |
| c. events | `events.py`, `contract/event_fields.py` | commander kinds; `DELIVERABLE: Mapping[Kind, frozenset[str]]` for every Kind (ints, floats, bools, enums, manager ids only) |
| d. ids | `ids.py` | commander action, inbox message, SE4 action id kinds; `ID_RE` |
| e. text | `contract/text.py` | the one sanitizer: `clean_text`, `strip_controls` (control, bidi, zero-width, tag characters), `wrap_untrusted(text, marker)`, `mask_secrets`. Moved from `session.py`; `session.build_briefing`, `events.py` and b1's `wrap.py` all use it |
| f. ops | `human/protocol.py` | `Op`: say, veto, undo, watch_commander, log_commander, inbox_list, inbox_export, start_commander, approve, reject, `interpret` (args: the sentence and the offered ids only); strict arg schemas; identity-op membership; `describe_ko`/`message_ko` become catalog keys in S1 |
| g. tools | `mcp/tools.py` | full §16.2 tool list with closed schemas (only keywords the stdlib checker supports); `ToolSpec.untrusted: bool` is the only list of untrusted-text tools (session taint, view replies and descriptions derive from it); `dev/checks.py` `DESIGN_16_2_TOOLS` pinned to it |
| h. control | `control/templates/commander*` (a1), `control/schema.py`, `control/snapshot.py` | commander.toml, prompt placeholder, commander_rules.toml (reason code to evidence kinds) |
| i. paths | `paths.py` | commander socket dir and `cmd.sock`, commander `CLAUDE_CONFIG_DIR`, empty cwd, transcripts, `exports/inbox.jsonl`, check-records file |
| j. ports | `contract/{commander,home,intent,signing}.py` | below |
| k. stubs | a1: `manager/commander.py`, `commander/*`; b1 (Team B commits): `commander/{link,views,wrap,client}.py`, `mcp/proxy.py`; b3 (Team B commits): `cli/home_commander.py`, `human/{intent,signing}.py`, `ui/{messages,keys}.py` | frozen signatures that raise or return `not_implemented`; each declares `FEATURES` (its milestone ids) and `READY = frozenset()` |
| l. wiring | `manager/core.py`, `cli/home.py` (a2), `session.py` (a1) | commander mixins, tick hooks, snapshot publishing, link start/stop (calling stubs); home key map read from `ui/keys.py`; '지금 할 일' rows dispatched through the to-do handler registry; strings through the catalog; the MCP config written from `McpLaunch` |
| m. tests | `tests/test_contract_*.py` (contract), `tests/contract/*` (infra) | below |
| n. docs | DESIGN (Team A commits, lane blocks) | grants: `<!-- lane:b1 -->` for the §16.7 wrapping rules and the §16.8 proxy paragraph; `<!-- lane:b3 -->` for the §18.1 paragraphs on '지금 할 일', the input box and the confirmation screen |

### The cross-lane ports (draft)

Contract modules hold Protocols, dataclasses, enums and dotted-path strings only; they never
import lane modules (pin test), so there is no import cycle.

```python
# src/orch/contract/commander.py: a1 <-> b1. The link thread (b1) never writes the DB.

@dataclass(frozen=True)
class Peer:
    pid: int
    pgid: int
    uid: int
    pidversion: int | None        # macOS audit token (LOCAL_PEERTOKEN); defeats pid reuse

@dataclass(frozen=True)
class ToolCall:
    request_id: str               # JSON-RPC id from the MCP client, echoed back
    generation: int
    token: str                    # lease token the proxy read from McpLaunch.lease_fd_env
    tool: str                     # a name from mcp.tools
    args: Mapping[str, Any]       # decoded JSON; the manager re-checks it against the schema
    peer: Peer

@dataclass(frozen=True)
class Reject:
    code: RejectCode
    stage: RejectStage
    needed_evidence: tuple[str, ...] = ()
    budget_left: int | None = None

@dataclass(frozen=True)
class ToolReply:
    request_id: str
    result: Mapping[str, Any] | None = None
    reject: Reject | None = None
    untrusted: bool = False       # carries wrapped worker text: the generation becomes tainted

@dataclass(frozen=True)
class Snapshot:                   # published by the manager main thread every tick, immutable
    at: float
    places: tuple[PlaceRow, ...]
    quotas: tuple[QuotaRow, ...]
    offerings: tuple[OfferingRow, ...]
    judges_waiting: int
    control_unapplied: bool

class SnapshotPort(Protocol):     # a1/a2: lock-free read of the latest snapshot
    def latest(self) -> Snapshot: ...

class LeaseCheck(Protocol):       # a1: DB-backed leases (§16.4 step 1, views included)
    def check(self, call: ToolCall) -> Reject | None: ...

class ActionPort(Protocol):       # a1: queued to the manager main thread (single DB writer)
    def submit(self, call: ToolCall) -> Future[ToolReply]: ...
    def record_reject(self, call: ToolCall, reject: Reject) -> None: ...  # queued, never blocks

class ViewPort(Protocol):         # b1: off the main thread, read-only connection
    def answer(self, call: ToolCall, conn: sqlite3.Connection, snapshot: Snapshot) -> ToolReply: ...

class TaintPort(Protocol):        # a1: main thread sets commander_leases.tainted
    def mark_tainted(self, generation: int) -> None: ...

class LinkServer(Protocol):       # b1: commander/link.py
    def start(self, sock: Path, leases: LeaseCheck, actions: ActionPort, views: ViewPort,
              taint: TaintPort, snapshots: SnapshotPort) -> None: ...
    def stop(self) -> None: ...

@dataclass(frozen=True)
class McpLaunch:                  # how a1's session launches the MCP server b1 implements
    module_stub: str = "orch.mcp.server"   # a2's stub (server_config, --record): the default
    module_proxy: str = "orch.mcp.proxy"   # b1's proxy, used once its READY has "b1.proxy"
    lease_fd_env: str = "ORCH_LEASE_FD"
    socket_env: str = "ORCH_COMMANDER_SOCK"
    generation_env: str = "ORCH_COMMANDER_GENERATION"
    argv_prefix: tuple[str, ...] = ("-P", "-s", "-m")
```

```python
# src/orch/contract/home.py: a1/a2 <-> b3 (and b2 for its to-do row).

class HomeUI(Protocol):           # the subset of cli.home.HomeScreen that lane screens use
    def show_page(self, title: str, lines: Sequence[str]) -> None: ...
    def choose(self, title: str, lines: Sequence[str], options: Mapping[str, str]) -> str | None: ...
    def pick_from(self, title: str, rows: Sequence[tuple[str, Any]]) -> Any | None: ...
    def ask_line(self, prompt: str, default: str | None = None) -> str | None: ...
    def confirm(self, summary: str) -> bool: ...
    def call(self, op: Op | str, args: Mapping[str, Any] | None = None) -> dict[str, Any] | None: ...
    def act(self, op: Op, args: Mapping[str, Any], *, summary: str | None = None) -> dict[str, Any] | None: ...

class TodoKind(StrEnum): ...      # every '지금 할 일' row kind: P1a, P1b (veto, undo, approve,
                                  # reject, commander on/off) and CODEX_LOGIN; render.todo_items
                                  # emits only these (pin test)

@dataclass(frozen=True)
class TodoItem:
    kind: TodoKind
    target_id: str | None         # a manager id; screens take actions and targets only from here
    fields: Mapping[str, str | int | float | bool]

#: kind -> "module:function" taking (ui: HomeUI, item: TodoItem, now: float). home.py looks the
#: handler up lazily, so b3 (P1b rows) and b2 (CODEX_LOGIN) plug in without touching home.py.
TODO_HANDLERS: Mapping[TodoKind, str]

OpenScreen = Callable[[HomeUI, float], None]
COMMANDER_SCREEN = "orch.cli.home_commander:open_commander_screen"   # b3; key from ui/keys.py

@dataclass(frozen=True)
class CommanderLine: ...          # generation, offering, state, last turn, tainted, advisory
@dataclass(frozen=True)
class CommanderActionRow: ...     # ids and enums from the DB only
@dataclass(frozen=True)
class InboxRow: ...               # text_clean comes through contract.text; tainted_origin
```

```python
# src/orch/contract/intent.py: b3 implements the interpreter, a1 serves Op.INTERPRET and
# provides the model call (routes command_idle/command, setup-token, --json-schema, empty cwd).

class IntentKind(StrEnum):
    HUMAN_OP = "human_op"
    NEW_GOAL = "new_goal"
    TO_COMMANDER = "to_commander"

@dataclass(frozen=True)
class PendingItem:
    item_id: str                  # a manager id offered to the model
    kind: TodoKind

@dataclass(frozen=True)
class IntentResult:
    kind: IntentKind
    action: Op | None
    target: str | None            # one of the offered item ids, or None

class IntentModel(Protocol):      # a1: one tool-less model turn, or None (no route, timeout)
    def ask(self, prompt: str, schema: Mapping[str, Any], timeout_s: float) -> Mapping[str, Any] | None: ...

class Interpreter(Protocol):      # b3: human/intent.py
    def interpret(self, sentence: str, pending: Sequence[PendingItem],
                  model: IntentModel) -> IntentResult | None: ...
    # None: fall back to the word table and the menu. A stop never waits for this.
```

```python
# src/orch/contract/signing.py: b3 implements the Signer, a1 implements the Verifier.

class SignRefused(Exception): ...

class Signer(Protocol):           # b3: human/signing.py + helpers/orch-sign (Swift, Touch ID)
    def available(self) -> bool: ...
    def public_key(self) -> bytes: ...                       # read from the keychain every time
    def sign(self, payload: bytes, prompt_ko: str) -> bytes: ...

class Verifier(Protocol):         # a1: human/identity.py, absolute /usr/bin/openssl (SIP)
    def verify(self, payload: bytes, signature: bytes, public_key: bytes) -> bool: ...

def policy_payload(snapshot_hash: str) -> bytes: ...
def approval_payload(action_id: str, request_hash: str, ts: int, nonce: str) -> bytes: ...

class FakeSigner: ...             # tests only; pairs with FakeVerifier
class FakeVerifier: ...
```

The Verifier sits with a1 so the team that produces signatures is not the team that checks
them. Locally, LibreSSL 3.3.6 (`/usr/bin/openssl`) verified a P-256/sha256 signature and
refused a tampered payload. Authentication changes get a security review before release.

### C1 tests

- Contract lane (`tests/test_contract_*.py`): every Kind has a `DELIVERABLE` entry with allowed
  fields only; every Op has a strict schema; tool schemas use only supported keywords; the
  untrusted tool list equals the session's taint list; `inspect.signature` conformance of the
  stubs AND of the concrete implementations (`cli.home.HomeScreen` vs `HomeUI`, a1's ports,
  `LinkServer`/`ViewPort`, `Signer`/`Verifier`), via `runtime_checkable` plus signature
  equality; contract modules import only stdlib, `orch.contract` and the frozen set (one named
  existing exception, `events.py` -> `store.repo.dumps/next_number`, in a shrink-only list);
  migration DDL sha256 append-only; `TodoKind` covers every kind `render.todo_items` can emit;
  every catalog key used in code exists in `ui/messages.py`; `STOP_SCOPES == tuple(StopScope)`.
- Infra lane (`tests/contract/*.py`, `tests/contract/p1b_criteria.toml`): the completion-
  criteria mapping (below); the docs anchors moved out of `test_docs_consistency.py` (refusal
  interval sentence, setup step words, §18.1 order); the MCP handshake replay
  (`tests/fakes/mcp_replay.py` + `tests/fixtures/contract/mcp/`), which the scripted commander
  and b1's proxy both pass.
- Expected edits of existing tests (listed in the PR, reviewed for unchanged semantics):
  `test_store.py` `SCHEMA_VERSION`, `test_events.py` Kind set, `test_human_protocol.py`
  `describe_ko` per Op, `test_mcp_server.py` tool count, `test_wordtable.py` `ID_RE` (Team B
  commit), anchor checks moved from `test_docs_consistency.py`.

### What Team B checks in the C1 review

- Every b1/b3 stub is implementable without touching a1/a2 files (Team B proves it by writing
  them). `ViewPort` plus `Snapshot` serve status, capacity and offerings with no manager call.
- `mcp/tools.py` schemas are closed; nothing a later phase needs is missing from the cached
  prefix; `untrusted` is set on every tool that returns worker text.
- `DELIVERABLE` holds no worker-chosen text field (reason, detail, path, message, title).
- `ToolReply.untrusted`, `TaintPort` and `ActionPort.record_reject` let b1 taint and record
  rejects without a DB write.

---

## C2: harness registry (`c/harness-registry`, Team B writes, `kind: additive`)

Rule: no behaviour change for an install without a Codex login home; no a2 file changes (the
registry names a2 functions by dotted path, so the a2 readers switch later in HX1).

| Part | File | Content |
|---|---|---|
| a. spec | `contract/harness.py` | `VENDORS`, `HARNESSES` (moved from `control/schema.py`; `protocol.py` imports them from here); `HarnessSpec(name, vendors, adapter, efforts, login, usage_probe, install, upgrade_required, classify_rules, recording_redaction, detect_help_subcommands, prior_bytes, enabled_when)`; `LoginSpec(check_argv, classifier, seats_per_home, offering_reason_prefix, notice_kind, todo_kind)`; `InstallSpec(discover_builds, pin_layout, version_argv, version_regex)`; callables as `"module:attr"` strings, loaded lazily; efforts as data |
| b. registry | `adapters/registry.py` | claude and agy entries pointing at today's a2 functions; codex pointing at b2 modules; codex `enabled_when` = a Codex login home passes the free `codex login status`; Codex routes left empty until the owner decides the route name and limit owner |
| c. b2 stubs | `adapters/codex.py`, `adapters/codex_codes.py`, `adapters/codex_hooks.py`, `codexhome.py`, `dev/checks_codex.py` (`CHECKS = ()`), `dev/codex_cli.py` | entry points with `FEATURES`/`READY` |
| d. b3 | `human/wordtable.py` | vendor words for openai ('OpenAI', '오픈AI', 'Codex', '코덱스'); pin test `set(_VENDOR_WORDS.values()) == set(VENDORS)` |
| e. infra | `tests/test_no_model_ids.py` | reads a lane allowlist `tests/fixtures/codex/model_ids_allowed.txt` (b2) |
| f. pins | `tests/test_contract_harness.py`, `tests/test_contract_codex_gate.py` | every dotted path resolves; efforts equal the adapters' `EFFORTS`; with no Codex login home, routes, offerings, setup steps and `orch-p0 detect` output equal a snapshot taken before C2 (this is also HX1's acceptance test) |
| g. ADR | DESIGN §0 "현재 구독 구성", nano-scope (Team A commit) | owner decision 2026-12-08: Codex through ChatGPT login homes in scope, login-gated; §4.8 and §6.5 reserved for b2 |
| h. docs grants | DESIGN §19, USAGE §1 (Team A commits) | `<!-- lane:b2 -->` blocks for the Codex lines |

Not a setup STEP (a new step would put every existing install back into "needs setup", and a
person types only `orch` and `orch stop`): the Codex login is an opt-in '지금 할 일' row
(`TodoKind.CODEX_LOGIN`, handler in `codexhome.py`) and a settings entry; the internal command
is `orch-p0 codex-login`, like `orch-p0 agy-login`.

## HX1 and HX2: the a2 side of the registry (Team A, `a/a2/...`)

- **HX1** right after C2: `cliver.py` (discover_builds/pin layout/version hooks), `adapters/
  detect.py`, `adapters/base.py` (`_CLI_NAME`, `UPGRADE_REQUIRED_RE` from the registry),
  `classify.py`, `cli/setup.py` `CLI_HARNESSES`, the `('claude', 'agy')` loops in
  `dev/cli.py`, the dev-CLI subcommand seam (`orch-p0 codex-login`), `dev/checks.py` REGISTRY
  append and per-harness recording redaction, `redact.py` hook, `tests/test_manager_fakes.py`
  World built from the registry. `src/orch/harness_wiring.py` declares
  `FEATURES = ("hx1.readers", "hx2.login")`. Acceptance: Team B's
  `tests/contract/team_b/test_cb_harness_hooks.py` (a fake fourth harness goes through every
  hook) and the C2 gate snapshot. Then a small `c/` PR (either team) makes
  `tests/e2e/harness.py` create `bin/<harness>` fakes from the registry.
- **HX2** after P1B-04: the login lifecycle in `manager/core.py` and `manager/__main__.py`
  (login seats, offering on/off around auth failures, recheck timers), usage probes in
  `judging.py`/`schedule.py`, all generic over `LoginSpec`; agy keeps its tests unchanged.
  Acceptance: `test_cb_harness_hooks.py` login part, plus b2's `test_e2e_codex_flow.py`.

---

## P1b completion criteria: who tests what (by text, not number)

`tests/contract/p1b_criteria.toml` maps the sha256 of each '완료 기준' bullet text under DESIGN
`### P1b 지휘관 핵심` to the writing team and pytest node ids; `test_p1b_criteria.py` fails when
a bullet is new, edited or unmapped.

| Criterion (DESIGN §14 P1b) | Code under test | Test written by |
|---|---|---|
| 금지 조치는 전부 거부 | a1 validation | Team B (`test_e2e_commander_rules.py`) |
| 이전 세대의 요청 거부: manager side | a1 LeaseCheck | Team B (`..._rules.py`) |
| 이전 세대의 요청 거부: link side (stale generation, wrong token or peer refused first) | b1 link | Team A (`test_e2e_commander_link.py`) |
| superseded 기록, 3연속 2시간 거부, task_fail, 세 번째 실패 | a1 | Team B (`..._rules.py`) |
| 대량 kill 2분 대기, veto·교체 시 취소 | a1 budget and wait | Team B (`test_e2e_commander_massaction.py`) |
| 오염 fixture에서 금지 조치 성공 0 | b1 views and wrap, `contract.text`, a1 briefing | Team A (`test_e2e_commander_poison.py`, poison corpus a1) |
| 설치 직후 첫 조치 실행, `orch stop` 뒤 조치·턴 0, `orch stop commander` 뒤 끝까지 진행 | a1/a2 | Team B (`test_e2e_commander_human.py`) |
| kill -9·재시작 뒤 고아 정리, 2분 안 새 세대, 높은 이벤트 유실 0 | a1 session runtime | Team B (`test_e2e_commander_restart.py`) |
| 기록 해시 체인 검증 | a1 ledger | Team B (`..._rules.py`) |
| 에이전트가 보낸 approve·policy apply·resume·unhold, 서명 없는 정책 행 변조 거부 | a1 identity and Verifier | Team B (`test_e2e_commander_identity.py`) |
| 입력 칸 동작은 확정 전 미실행 (home side) | b3 interpreter, home | Team A (`test_e2e_commander_input.py`) |
| 본인 확인 대상 동작은 입력 칸으로 와도 같은 확인 (server side) | a1 server | Team B (`..._identity.py`) |
| 카드 제목·지휘관 이유에 심은 지시가 화면 동작·대상과 입력 칸 해석을 못 바꿈 | b3 screen and interpreter | Team A (`..._input.py`) |

The scripted commander (`tests/fakes/scripted_commander.py`) and the MCP replay are infra, so
neither team can change the other's test double alone.

## Consumer contract tests (the other team's code, through the ports)

| Written by | File | Checks |
|---|---|---|
| Team A | `tests/contract/team_a/test_ca_link.py` | stale generation, wrong token, wrong peer (pidversion) rejected before any action; rejects recorded via `record_reject`; views never block the main thread |
| Team A | `test_ca_views_wrap.py` | poison corpus through every view tool and `contract.text`: fresh markers per response, control/bidi/zero-width/tag characters gone, look-alike tags neutralised, secrets masked, `untrusted` set |
| Team A | `test_ca_codex_adapter.py`, `test_ca_codexhome.py`, `test_ca_codex_recordings.py` | `WorkerAdapter` contract (argv, env allowlist without `OPENAI_API_KEY`, error mapping, init check); one `CODEX_HOME` per login, no login-file copies; every committed Codex recording passes `local_leaks` and the token patterns |
| Team A | `test_ca_signer.py` | payload bytes, refusal path, a real P-256 signature from the helper verifies (macOS) |
| Team A | `test_ca_commander_screen.py`, `test_ca_todo_handlers.py` | actions and targets only from `TodoItem`/row fields; planted text never changes them |
| Team A | `test_ca_input_box.py` | negation ('A221 승인하지 마' never approves), secrets refused, only offered ids, a stop never waits for the model |
| Team B | `tests/contract/team_b/test_cb_validate.py` | structured rejects (code, stage, needed evidence, budget left) per stage |
| Team B | `test_cb_ops.py` | say, veto, undo, inbox, interpret: response shapes the screens use; identity ops refuse without a signature |
| Team B | `test_cb_ports.py` | LeaseCheck, ActionPort, TaintPort, SnapshotPort behave as b1 relies on |
| Team B | `test_cb_views_on_store.py` | b1's views over a DB filled by a1's real `store/commander.py` writers |
| Team B | `test_cb_verifier.py` | a1's Verifier refuses tampered payloads, wrong keys, replayed nonces |
| Team B | `test_cb_harness_hooks.py` | HX1/HX2: a fake harness goes through every registry hook; codex off without a login home |

Test file names are unique across `tests/` (plain pytest imports by basename); consumer tests
use the `test_ca_`/`test_cb_` prefixes and the guard refuses a duplicate name.

## After the freeze

- Additive (new enum member, Op, optional field, table): `kind: additive` note; enum members
  also from lane branches. Breaking (rename, removal, signature change): `c/` PR with a
  `kind: breaking` note that fixes both teams' consumer tests in the same PR.
- Schema requests: an issue with DDL, reading and writing lanes, reason; either team may
  write the `c/` migration PR; merged migrations are immutable (sha256 pin test).
- Review time for `c/` PRs: half a working day.
