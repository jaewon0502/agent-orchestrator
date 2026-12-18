"""Python side of the orch-store parity test (crates/orch-store/tests/python_parity.rs).

Runs the frozen reference ``src/orch/store`` on database files the Rust test names and
prints JSON. No network.

Usage: python3 -I driver.py <repository>/src <command> <db>
Commands:
  schema <db>    migrate a new database; print its schema (sqlite_master) and version
  seed <db>      migrate a new database, write rows through the reference, print what the
                 reference's read queries answer
  old <db>       write a schema 2 database with rows (raw SQL, as a P1a manager left it)
  migrate <db>   run the reference migrate on an existing database; print the new version
  dump <db>      print the schema and every table's rows
  write <db>     open a database (made by the Rust store), migrate it, write a goal and read
                 it back; print the version and the goal id
  ops <db>       migrate a new database and run the write ops given as JSON on stdin
                 (counters, id formats, events, stops, kv); print each op's result
  work <db>      the same for the manager loop's writes (repos, goals, cards, holds,
                 lineages, strikes, attempts, verdicts, merges)
  apply <db>     the same for what ``orch policy apply`` records (snapshots, offerings,
                 hosts), offerings disabled between applies (tests/apply_parity.rs)
"""

from __future__ import annotations

import json
import sqlite3
import sys
from dataclasses import asdict
from types import SimpleNamespace

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 4:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

try:
    from orch import events, ids
    from orch.model import (
        AttemptRecord,
        Card,
        CardKind,
        CardSpec,
        CardState,
        Diversity,
        Effect,
        Finding,
        Goal,
        GoalState,
        HoldFingerprint,
        HoldKind,
        MergeStatus,
        Repo,
        RoleName,
        Size,
        Verdict,
        VerdictValue,
    )
    from orch.store import db
    from orch.store import repo as store
    from orch.types import Outcome
except ImportError as e:  # the Rust test prints this and fails
    sys.exit(f"cannot import the orch reference from {sys.argv[1]}: {e}")

T0 = 1_000_000.0


def schema(conn: sqlite3.Connection) -> dict:
    rows = conn.execute(
        "SELECT type, name, tbl_name, sql FROM sqlite_master "
        "WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name"
    ).fetchall()
    return {"version": db.user_version(conn), "master": [list(r) for r in rows]}


def goal(g: Goal) -> dict:
    return {
        "id": g.id,
        "repo_id": g.repo_id,
        "prompt": g.prompt,
        "state": GoalState(g.state).value,
        "milestone": g.milestone,
        "allowed_effects": [Effect(e).value for e in g.allowed_effects],
        "created_at": g.created_at,
    }


def card(c: Card) -> dict:
    return {
        "id": c.id,
        "goal_id": c.goal_id,
        "repo_id": c.repo_id,
        "lineage_id": c.lineage_id,
        "slug": c.spec.slug,
        "kind": CardKind(c.spec.kind).value,
        "spec": json.loads(store.spec_to_json(c.spec)),
        "state": CardState(c.state).value,
        "acceptance_ref": c.acceptance_ref,
        "acceptance_hashes": [list(p) for p in c.acceptance_hashes],
        "hold_reason": c.hold_reason,
        "created_at": c.created_at,
        "hold_kind": None if c.hold_kind is None else HoldKind(c.hold_kind).value,
    }


def lineage(ln: store.Lineage) -> dict:
    d = asdict(ln)
    d["owns_paths"] = list(ln.owns_paths)
    d["test_ids"] = list(ln.test_ids)
    return d


def attempt(conn: store.Connection, a: AttemptRecord) -> dict:
    u = store.attempt_usage(conn, a.id)
    assert u is not None
    return {
        "id": a.id,
        "card_id": a.card_id,
        "lineage_id": a.lineage_id,
        "role": RoleName(a.role).value,
        "offering_id": a.offering_id,
        "host_id": a.host_id,
        "base_sha": a.base_sha,
        "start_tree": a.start_tree,
        "started_at": a.started_at,
        "ended_at": a.ended_at,
        "outcome": None if a.outcome is None else Outcome(a.outcome).value,
        "reason": a.reason,
        "result_tree": a.result_tree,
        "pgid": a.pgid,
        "counts_as_failure": a.counts_as_failure,
        "served_model": u.served_model,
        "tokens_in": u.tokens_in,
        "tokens_out": u.tokens_out,
        "cache_read_tokens": u.cache_read_tokens,
        "cache_write_tokens": u.cache_write_tokens,
        "usd_est": u.usd_est,
        "content_id": a.content_id,
        "size_actual": None if a.size_actual is None else Size(a.size_actual).value,
    }


def event(e: events.EventRecord) -> dict:
    return {
        "id": e.id,
        "ts": e.ts,
        "kind": e.kind.value,
        "level": e.level.value,
        "subject_ids": e.subject_ids,
        "payload": e.payload,
    }


def seed(conn: store.Connection) -> dict:
    db.migrate(conn)
    store.insert_repo(conn, Repo(id="R1", source_path="/src/r1", canonical_path="/c/R1.git"), now=T0)
    store.insert_repo(conn, Repo(id="R2", source_path="/src/r2", canonical_path="/c/R2.git"), now=T0)
    store.insert_goal(
        conn,
        Goal(id="G1", repo_id="R1", prompt="첫 목표", state=GoalState.ACTIVE, allowed_effects=(Effect.SE1,)),
        now=T0,
    )
    store.insert_goal(
        conn,
        Goal(id="G2", repo_id="R2", prompt="second", state=GoalState.NEEDS_CARDS, milestone="m1"),
        now=T0 + 1,
    )
    store.insert_goal(conn, Goal(id="G3", repo_id="R1", prompt="third", state=GoalState.DONE), now=T0 + 2)
    l1 = store.create_lineage(conn, "R1", owns_paths=["src/a.py"], test_ids=["t::a"], now=T0)
    l2 = store.create_lineage(conn, "R1", now=T0)
    l3 = store.create_lineage(conn, "R2", now=T0)
    store.hold_lineage(conn, l2, "three strikes", now=T0 + 5)

    def spec(slug: str, kind: CardKind, deps: tuple[str, ...] = ()) -> CardSpec:
        return CardSpec(
            slug=slug,
            kind=kind,
            title=f"title {slug}",
            instructions="do it",
            depends_on=deps,
            owns_paths=("src/a.py",),
            size_planned=Size.STANDARD,
        )

    c = [store.next_id(conn, ids.Kind.CARD) for _ in range(4)]
    store.insert_cards(
        conn,
        [
            Card(
                id=c[0],
                goal_id="G1",
                repo_id="R1",
                lineage_id=l1,
                spec=spec("a", CardKind.TEST),
                state=CardState.READY,
            ),
            Card(
                id=c[1],
                goal_id="G1",
                repo_id="R1",
                lineage_id=l1,
                spec=spec("b", CardKind.BUILD, (c[0],)),
                state=CardState.WAITING,
            ),
            Card(
                id=c[2],
                goal_id="G1",
                repo_id="R1",
                lineage_id=l2,
                spec=spec("c", CardKind.CHORE),
                state=CardState.READY,
            ),
            Card(
                id=c[3],
                goal_id="G2",
                repo_id="R2",
                lineage_id=l3,
                spec=spec("d", CardKind.PLAN, (c[0], c[2])),
                state=CardState.WAITING,
            ),
        ],
        now=T0,
    )
    store.set_acceptance(
        conn, c[0], "refs/orch/acceptance/x", [("tests/b.py", "ff"), ("tests/a.py", "ee")], now=T0
    )
    store.hold_card(
        conn,
        c[2],
        "card problem",
        kind=HoldKind.CARD_PROBLEM,
        fingerprint=HoldFingerprint(
            spec_sha256="abc", base_tree="t1", policy_hash=None, acceptance_ref=None, r2_images=(("h", "i"),)
        ),
        facts={"report": ["one", 2]},
        now=T0 + 3,
    )
    store.hold_card(conn, c[3], "old style hold", now=T0 + 4)
    conn.execute("UPDATE cards SET hold_kind = 'from_the_future' WHERE id = ?", (c[3],))
    for i, (cid, lid, start) in enumerate([(c[0], l1, T0 + 10), (c[0], l1, T0 + 5), (c[2], l2, T0 + 7)]):
        store.insert_attempt(
            conn,
            AttemptRecord(
                id=f"A{i + 1}",
                card_id=cid,
                lineage_id=lid,
                role=RoleName.TEST,
                offering_id="claude-opus",
                host_id="mac",
                base_sha="b" * 40,
                start_tree="s" * 40,
                started_at=start,
            ),
        )
    store.finish_attempt(
        conn,
        "A2",
        outcome=Outcome.TASK_FAIL,
        reason="tests failed",
        counts_as_failure=True,
        usage=store.AttemptUsage(served_model="opus", tokens_in=10, tokens_out=20, usd_est=0.5),
        ended_at=T0 + 9,
    )
    store.set_attempt_content_id(conn, "A2", "cid")
    store.set_attempt_size(conn, "A2", Size.LARGE)
    store.set_attempt_pgid(conn, "A1", 4242)
    for n in range(7):
        events.emit(
            conn,
            events.Kind.CARD_STATE,
            ("info", "warn", "high")[n % 3],
            subject_ids={"card": c[n % 4]},
            payload={"n": n, "text": "상태"},
            now=T0 + n,
        )
    store.add_stop(conn, store.StopScope.ALL, now=T0)
    s2 = store.add_stop(conn, store.StopScope.CARD, c[1], now=T0 + 1)
    store.add_stop(conn, store.StopScope.OFFERING, "claude-opus", now=T0 + 2)
    store.clear_stop(conn, store.StopScope.CARD, c[1], now=T0 + 3)
    assert s2
    store.kv_set(conn, "paused", {"why": "owner"}, now=T0)

    out: dict = {"cards": c, "hold_kinds": [k.value for k in HoldKind]}
    out["get_goal G2"] = goal(store.get_goal(conn, "G2"))
    out["get_goal G9"] = None
    out["list_goals"] = [goal(g) for g in store.list_goals(conn)]
    out["list_goals R1"] = [goal(g) for g in store.list_goals(conn, repo_id="R1")]
    out["list_goals active,done"] = [
        goal(g) for g in store.list_goals(conn, states=[GoalState.ACTIVE, GoalState.DONE])
    ]
    out["list_goals R2 done"] = [
        goal(g) for g in store.list_goals(conn, repo_id="R2", states=[GoalState.DONE])
    ]
    out["get_card 0"] = card(store.get_card(conn, c[0]))
    out["list_cards"] = [card(x) for x in store.list_cards(conn)]
    out["list_cards G1 ready"] = [
        card(x) for x in store.list_cards(conn, goal_id="G1", states=[CardState.READY])
    ]
    out["list_cards lineage"] = [card(x) for x in store.list_cards(conn, lineage_id=l1)]
    out["list_cards R2 held,waiting"] = [
        card(x) for x in store.list_cards(conn, repo_id="R2", states=[CardState.HELD, CardState.WAITING])
    ]
    out["deps 3"] = store.card_dependencies(conn, c[3])
    out["dependents 0"] = store.card_dependents(conn, c[0])
    for i in (0, 2, 3):
        h = store.card_hold(conn, c[i])
        out[f"hold {i}"] = (
            None
            if h is None
            else {
                "card_id": h.card_id,
                "reason": h.reason,
                "kind": None if h.kind is None else HoldKind(h.kind).value,
                "fingerprint": None if h.fingerprint is None else store._fingerprint_to_dict(h.fingerprint),
                "facts": h.facts,
            }
        )
    out["get_lineage 2"] = lineage(store.get_lineage(conn, l2))
    out["list_lineages R1"] = [lineage(x) for x in store.list_lineages(conn, "R1")]
    out["list_lineages R1 held"] = [lineage(x) for x in store.list_lineages(conn, "R1", held=True)]
    out["list_lineages R1 free"] = [lineage(x) for x in store.list_lineages(conn, "R1", held=False)]
    out["get_attempt A2"] = attempt(conn, store.get_attempt(conn, "A2"))
    out["running"] = [attempt(conn, a) for a in store.list_running_attempts(conn)]
    out["attempts 0"] = [attempt(conn, a) for a in store.list_attempts_for_card(conn, c[0])]
    out["events"] = [event(e) for e in events.list_events(conn)]
    out["events limit 3"] = [event(e) for e in events.list_events(conn, limit=3)]
    out["events warn"] = [event(e) for e in events.list_events(conn, level="warn")]
    out["events since E2 limit 3"] = [event(e) for e in events.list_events(conn, since_id="E2", limit=3)]
    out["events since E5 high"] = [event(e) for e in events.list_events(conn, since_id="E5", level="high")]
    out["stops"] = [asdict(s) | {"scope": s.scope.value} for s in store.active_stops(conn)]
    out["kv paused"] = store.kv_get(conn, "paused")
    out["kv missing"] = store.kv_get(conn, "nothing")
    return out


def old(conn: store.Connection) -> None:
    """A schema 2 database with rows, as a P1a manager left it before schema 3."""
    for version, script in enumerate(db.MIGRATIONS[:2], start=1):
        with conn:
            for stmt in db._statements(script):
                conn.execute(stmt)
            conn.execute(f"PRAGMA user_version = {version}")
    with conn:
        conn.execute(
            "INSERT INTO repos(id, source_path, canonical_path, default_branch, created_at) "
            "VALUES ('R1', '/s', '/c', 'main', 1)"
        )
        conn.execute(
            "INSERT INTO goals VALUES ('G1', 'R1', 'p', 'active', NULL, '[]', 1, 1)",
        )
        for lid, strikes, updated in (("L1", 2, 5.0), ("L2", 0, 6.0), ("L3", 3, 7.5)):
            conn.execute(
                "INSERT INTO lineages(id, repo_id, owns_paths, test_ids, strikes, created_at, updated_at) "
                "VALUES (?, 'R1', '[]', '[]', ?, 1, ?)",
                (lid, strikes, updated),
            )
        conn.execute(
            "INSERT INTO cards(id, goal_id, repo_id, lineage_id, slug, kind, spec, state, hold_reason, "
            "created_at, updated_at) "
            "VALUES ('C00001', 'G1', 'R1', 'L3', 's', 'build', '{}', 'held', 'old', 1, 1)"
        )
        conn.execute(
            "INSERT INTO attempts(id, card_id, lineage_id, role, offering_id, host_id, base_sha, start_tree, "
            "started_at) VALUES ('A1', 'C00001', 'L3', 'build', 'o', 'mac', 'b', 's', 2)"
        )


def dump(conn: sqlite3.Connection) -> dict:
    out = schema(conn)
    tables = {}
    for (name,) in conn.execute(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name"
    ):
        rows = conn.execute(f'SELECT * FROM "{name}" ORDER BY rowid').fetchall()
        tables[name] = [list(r) for r in rows]
    out["tables"] = tables
    return out


def ops(conn: store.Connection, script: list[list]) -> list:
    """Run the write ops the Rust test lists (read from stdin); return each one's result.

    An op the reference refuses with ValueError answers "error". An event's payload must be
    one ``events.emit`` stores unchanged, so the Rust side can store it as it is.
    """
    db.migrate(conn)
    out: list = []
    for op, *args in script:
        try:
            if op == "next_number":
                out.append(store.next_number(conn, ids.Kind(args[0])))
            elif op == "format_id":
                out.append(ids.format_id(ids.Kind(args[0]), args[1]))
            elif op == "kv_set":
                key, value, now = args
                out.append(store.kv_set(conn, key, value, now=now))
            elif op in ("add_stop", "clear_stop"):
                scope, target, now = args
                fn = store.add_stop if op == "add_stop" else store.clear_stop
                out.append(fn(conn, store.StopScope(scope), target, now=now))
            elif op == "event":
                kind, level, subjects, payload, now = args
                eid = events.emit(conn, kind, level, subject_ids=subjects, payload=payload, now=now)
                (stored,) = conn.execute("SELECT payload FROM events WHERE id = ?", (eid,)).fetchone()
                if stored != store.dumps(payload):
                    sys.exit(f"emit changed the payload {payload!r} to {stored!r}")
                out.append(eid)
            else:
                sys.exit(f"unknown op {op!r}")
        except ValueError:
            out.append("error")
    return out


def work(conn: store.Connection, script: list[list]) -> list:
    """Run the manager-loop write ops the Rust test lists; return each one's result.

    KeyError answers "not_found", ValueError "invalid" and sqlite3.IntegrityError
    "integrity"; a failed op leaves nothing behind (its ``with conn:`` rolls back).
    """
    db.migrate(conn)
    out: list = []

    def fp(d: dict | None) -> HoldFingerprint | None:
        if d is None:
            return None
        return HoldFingerprint(
            spec_sha256=d["spec_sha256"],
            base_tree=d["base_tree"],
            policy_hash=d["policy_hash"],
            acceptance_ref=d["acceptance_ref"],
            r2_images=tuple((h, i) for h, i in d["r2_images"]),
        )

    def run(op: str, a: dict) -> object:
        now = a.get("now")
        if op == "insert_repo":
            store.insert_repo(
                conn,
                Repo(
                    id=a["id"],
                    source_path=a["source_path"],
                    canonical_path=a["canonical_path"],
                    default_branch=a["default_branch"],
                    remote_url=a["remote_url"],
                    public=a["public"],
                ),
                now=now,
            )
            return None
        if op == "get_repo":
            r = store.get_repo(conn, a["id"])
            return None if r is None else asdict(r)
        if op == "list_repos":
            return [r.id for r in store.list_repos(conn)]
        if op == "insert_goal":
            g = Goal(
                id=a["id"],
                repo_id=a["repo_id"],
                prompt=a["prompt"],
                state=GoalState(a["state"]),
                milestone=a["milestone"],
                allowed_effects=tuple(Effect(e) for e in a["allowed_effects"]),
                created_at=a["created_at"] or 0.0,
            )
            store.insert_goal(conn, g, now=now)
            return None
        if op == "set_goal_state":
            store.set_goal_state(conn, a["goal_id"], GoalState(a["state"]), now=now)
            return None
        if op == "create_lineage":
            return store.create_lineage(
                conn, a["repo_id"], owns_paths=a["owns_paths"], test_ids=a["test_ids"], now=now
            )
        if op == "insert_lineage":
            from orch.manager.repos import insert_lineage

            with conn:
                insert_lineage(
                    conn,
                    a["lineage_id"],
                    a["repo_id"],
                    owns_paths=a["owns_paths"],
                    test_ids=a["test_ids"],
                    now=now,
                )
            return None
        if op == "extend_lineage":
            ln = store.extend_lineage(
                conn, a["lineage_id"], owns_paths=a["owns_paths"], test_ids=a["test_ids"], now=now
            )
            return asdict(ln)
        if op == "insert_cards":
            cards = [
                Card(
                    id=c["id"],
                    goal_id=c["goal_id"],
                    repo_id=c["repo_id"],
                    lineage_id=c["lineage_id"],
                    spec=store.spec_from_dict(c["spec"]),
                    state=CardState(c["state"]),
                    acceptance_ref=c["acceptance_ref"],
                    acceptance_hashes=tuple((p, h) for p, h in c["acceptance_hashes"]),
                    hold_reason=c["hold_reason"],
                    created_at=c["created_at"] or 0.0,
                    hold_kind=None if c["hold_kind"] is None else HoldKind(c["hold_kind"]),
                )
                for c in a["cards"]
            ]
            store.insert_cards(conn, cards, now=now)
            return None
        if op == "set_card_state":
            exp = a["expect"]
            return store.set_card_state(
                conn,
                a["card_id"],
                CardState(a["state"]),
                expect=None if exp is None else [CardState(s) for s in exp],
                now=now,
            )
        if op == "set_acceptance":
            store.set_acceptance(conn, a["card_id"], a["ref"], [tuple(p) for p in a["hashes"]], now=now)
            return None
        if op == "hold_card":
            return store.hold_card(
                conn,
                a["card_id"],
                a["reason"],
                kind=None if a["kind"] is None else HoldKind(a["kind"]),
                fingerprint=fp(a["fingerprint"]),
                facts=a["facts"],
                now=now,
            )
        if op == "unhold_card":
            to = a["to_state"]
            return store.unhold_card(
                conn, a["card_id"], to_state=None if to is None else CardState(to), now=now
            )
        if op == "card_hold":
            h = store.card_hold(conn, a["card_id"])
            if h is None:
                return None
            return {
                "kind": None if h.kind is None else h.kind.value,
                "reason": h.reason,
                "fingerprint": None if h.fingerprint is None else store._fingerprint_to_dict(h.fingerprint),
                "facts": h.facts,
            }
        if op == "add_strike":
            return store.add_strike(
                conn,
                a["lineage_id"],
                card_id=a["card_id"],
                test_ids=a["test_ids"],
                attempt_id=a["attempt_id"],
                verdict_id=a["verdict_id"],
                reason=a["reason"],
                now=now,
            )
        if op == "reset_strikes":
            store.reset_strikes(conn, a["lineage_id"], now=now)
            return None
        if op == "clear_strikes":
            return store.clear_strikes(conn, a["lineage_id"], a["ids"], now=now)
        if op == "open_strikes":
            return [asdict(s) for s in store.open_strikes(conn, a["lineage_id"])]
        if op == "add_superseded":
            return store.add_superseded(conn, a["lineage_id"], now=now)
        if op == "reset_superseded":
            store.reset_superseded(conn, a["lineage_id"], now=now)
            return None
        if op == "hold_lineage":
            store.hold_lineage(conn, a["lineage_id"], a["reason"], now=now)
            return None
        if op == "unhold_lineage":
            store.unhold_lineage(conn, a["lineage_id"], now=now)
            return None
        if op == "insert_attempt":
            store.insert_attempt(
                conn,
                AttemptRecord(
                    id=a["id"],
                    card_id=a["card_id"],
                    lineage_id=a["lineage_id"],
                    role=RoleName(a["role"]),
                    offering_id=a["offering_id"],
                    host_id=a["host_id"],
                    base_sha=a["base_sha"],
                    start_tree=a["start_tree"],
                    started_at=a["started_at"],
                    pgid=a["pgid"],
                ),
            )
            return None
        if op == "set_attempt_pgid":
            store.set_attempt_pgid(conn, a["attempt_id"], a["pgid"])
            return None
        if op == "finish_attempt":
            u = a["usage"]
            return store.finish_attempt(
                conn,
                a["attempt_id"],
                outcome=Outcome(a["outcome"]),
                reason=a["reason"],
                result_tree=a["result_tree"],
                counts_as_failure=a["counts_as_failure"],
                usage=None if u is None else store.AttemptUsage(**u),
                ended_at=a["ended_at"],
            )
        if op == "set_attempt_content_id":
            store.set_attempt_content_id(conn, a["attempt_id"], a["content_id"])
            return None
        if op == "set_attempt_size":
            size = a["size"]
            store.set_attempt_size(conn, a["attempt_id"], None if size is None else Size(size))
            return None
        if op == "insert_verdict":
            v = Verdict(
                card_id=a["card_id"],
                attempt_id=a["attempt_id"],
                head_sha=a["head_sha"],
                patch_id=a["patch_id"],
                diff_sha256=a["diff_sha256"],
                verifier_offering=a["verifier_offering"],
                served_model=a["served_model"],
                diversity=Diversity(a["diversity"]),
                rubric_version=a["rubric_version"],
                verdict=VerdictValue(a["verdict"]),
                findings=tuple(Finding(**f) for f in a["findings"]),
                repro_tests=tuple(a["repro_tests"]),
            )
            return store.insert_verdict(conn, v, cost_usd=a["cost_usd"], now=now, content_id=a["content_id"])
        if op == "find_pass":
            r = store.find_pass_by_patch_id(
                conn,
                a["card_id"],
                a["patch_id"],
                merge_eligible=a["merge_eligible"],
                content_id=a["content_id"],
            )
            return None if r is None else r.id
        if op == "verdicts_by_patch_id":
            rs = store.verdicts_by_patch_id(conn, a["card_id"], a["patch_id"], content_id=a["content_id"])
            return [r.id for r in rs]
        if op == "lineage_fails":
            rs = store.lineage_fails_by_patch_id(
                conn, a["card_id"], a["patch_id"], content_id=a["content_id"]
            )
            return [r.id for r in rs]
        if op == "latest_verdict":
            r = store.latest_verdict_for_card(conn, a["card_id"])
            return None if r is None else r.id
        if op == "enqueue_merge":
            return store.enqueue_merge(conn, a["repo_id"], a["card_id"], patch_id=a["patch_id"], now=now)
        if op == "set_merge_status":
            m = store.set_merge_status(
                conn,
                a["merge_id"],
                MergeStatus(a["status"]),
                candidate_sha=a["candidate_sha"],
                expected_old_sha=a["expected_old_sha"],
                reason=a["reason"],
                now=now,
            )
            return asdict(m)
        if op == "list_queued_merges":
            return [m.id for m in store.list_queued_merges(conn, a["repo_id"])]
        if op == "get_committing":
            return [m.id for m in store.get_committing(conn, a["repo_id"])]
        if op == "card_merged_at":
            return store.card_merged_at(conn, a["card_id"])
        sys.exit(f"unknown op {op!r}")

    for op, a in script:
        try:
            out.append(run(op, a))
        except KeyError:
            out.append("not_found")
        except ValueError:
            out.append("invalid")
        except sqlite3.IntegrityError:
            out.append("integrity")
    return out


def apply(conn: store.Connection, script: list[list]) -> list:
    """Run the records of ``orch policy apply`` the Rust test lists (read from stdin), with
    offerings disabled between applies; return each op's result: a snapshot's id, or
    "not_found" for a disable with no row."""
    db.migrate(conn)
    out: list = []
    for op, *args in script:
        if op == "snapshot":
            digest, files, now = args
            out.append(store.insert_policy_snapshot(conn, digest, files, now=now))
        elif op == "offerings":
            items, now = args
            store.upsert_offerings(conn, [SimpleNamespace(**o) for o in items], now=now)
            out.append(None)
        elif op == "hosts":
            items, now = args
            store.upsert_hosts(conn, dict(items), now=now)
            out.append(None)
        elif op == "disable":
            offering_id, reason, now = args
            try:
                store.disable_offering(conn, offering_id, reason, now=now)
                out.append(None)
            except KeyError:
                out.append("not_found")
        else:
            sys.exit(f"unknown op {op!r}")
    return out


cmd, path = sys.argv[2], sys.argv[3]
if cmd == "schema":
    conn = db.open_db(path)
    db.migrate(conn)
    result: object = schema(conn)
elif cmd == "seed":
    result = seed(db.open_db(path))
elif cmd == "old":
    old(db.open_db(path))
    result = "ok"
elif cmd == "migrate":
    result = db.migrate(db.open_db(path))
elif cmd == "dump":
    result = dump(db.open_db(path, readonly=True))
elif cmd == "ops":
    result = ops(db.open_db(path), json.load(sys.stdin))
elif cmd == "apply":
    result = apply(db.open_db(path), json.load(sys.stdin))
elif cmd == "work":
    result = work(db.open_db(path), json.load(sys.stdin))
elif cmd == "write":
    conn = db.open_db(path)
    v = db.migrate(conn)
    store.insert_repo(conn, Repo(id="R9", source_path="/w", canonical_path="/w.git"), now=T0)
    store.insert_goal(conn, Goal(id="G9", repo_id="R9", prompt="from python", state=GoalState.ACTIVE), now=T0)
    g = store.get_goal(conn, "G9")
    result = {"version": v, "goal": None if g is None else g.id}
else:
    sys.exit(f"unknown command {cmd!r}")
print(json.dumps(result, ensure_ascii=False))
