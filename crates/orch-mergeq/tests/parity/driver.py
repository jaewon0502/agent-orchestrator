"""Python side of the orch-mergeq parity test (crates/orch-mergeq/tests/python_parity.rs).

Runs the frozen reference ``src/orch/mergeq.py`` (``commit_merge`` and ``recover``) on the
situations the Rust test lists, each in a fresh temporary git repository and database, and
prints what came out: the outcome kind, the merge row status, the card state and where main
is. The reference is called as it is; only the world around it is arranged (a racing main,
a stale ref lock, a held repository lock, a failing ``update-ref``). No network.

Usage: python3 -I driver.py <repository>/src < scenarios
Input, one line per scenario: ``name call lock repo main cas main_after cand`` (``-`` when
not used). Output, one line per scenario: ``name kind row card main``.
"""

from __future__ import annotations

import os
import subprocess
import sys
import tempfile
from pathlib import Path

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 2:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

try:
    from orch import ids, mergeq
    from orch.envbuild import MANAGER_GITCONFIG
    from orch.gitops import FILE_MODE, Canonical, Git, GitError, TreeEntry
    from orch.model import Card, CardKind, CardSpec, CardState, Goal, GoalState, MergeStatus, Repo
    from orch.store import repo as store
    from orch.store.db import migrate, open_db
except ImportError as e:  # the Rust test prints this and fails
    sys.exit(f"cannot import the orch reference from {sys.argv[1]}: {e}")

T0 = 1_000_000.0
MAIN = "refs/heads/main"


class World:
    """A canonical bare repository with one commit, and a database with one card MERGING."""

    def __init__(self, tmp: Path) -> None:
        cfg = tmp / "gitconfig"
        cfg.write_text(MANAGER_GITCONFIG, encoding="utf-8")
        self.git = Git(cfg)
        self.canonical = _bare(self.git, tmp / "R1.git")
        c = self.canonical
        seed = c.rev_parse(MAIN)
        self.old = c.commit_tree(self._tree({"README.md": b"hello\n"}), [seed], "old")
        assert c.update_ref_cas(MAIN, self.old, seed)
        self.cand = c.commit_tree(
            self._tree({"README.md": b"hello\n", "a.py": b"A = 1\n"}), [self.old], "cand"
        )
        self.other = c.commit_tree(self._tree({"README.md": b"other\n"}), [self.old], "other")
        self.desc = c.commit_tree(
            self._tree({"README.md": b"hello\n", "a.py": b"A = 1\n", "b.py": b"B = 2\n"}),
            [self.cand],
            "later",
        )

        self.conn = open_db(tmp / "orch.db")
        migrate(self.conn)
        store.insert_repo(self.conn, Repo(id="R1", source_path=str(tmp), canonical_path=str(c.path)), now=T0)
        store.insert_goal(
            self.conn, Goal(id="G1", repo_id="R1", prompt="parity", state=GoalState.ACTIVE), now=T0
        )
        lineage = store.create_lineage(self.conn, "R1", now=T0)
        spec = CardSpec(slug="parity", kind=CardKind.CHORE, title="parity", instructions="-")
        self.card = Card(
            id=store.next_id(self.conn, ids.Kind.CARD),
            goal_id="G1",
            repo_id="R1",
            lineage_id=lineage,
            spec=spec,
            state=CardState.MERGING,
        )
        store.insert_cards(self.conn, [self.card], now=T0)
        self.merge_id = store.enqueue_merge(self.conn, "R1", self.card.id, now=T0)

    def _tree(self, files: dict[str, bytes]) -> str:
        c = self.canonical
        entries = {}
        for path, data in files.items():
            oid = c.run(["hash-object", "-w", "--stdin"], input=data).stdout.decode().strip()
            entries[path] = TreeEntry(FILE_MODE, "blob", oid)
        return c.write_tree(entries)

    def move_main(self, to: str) -> None:
        """Someone else moves main (git directly, never through a patched method)."""
        current = self.canonical.ref_value(MAIN)
        self.canonical.run(["update-ref", MAIN, to, current or ""])

    def candidate(self) -> mergeq.Candidate:
        return mergeq.Candidate(
            card_id=self.card.id,
            end_to_end=False,
            main_ref=MAIN,
            main_old=self.old,
            base_commit=self.old,
            tree=self.canonical.tree_of(self.cand),
            commit=self.cand,
            conflicts=(),
            patch_id="p",
            diff_sha256="d",
            content_id="c",
            touched_context=False,
            context_hits=(),
            touched_sensitive=False,
            sensitive_hits=(),
            card_sensitive=False,
            subject="orch: parity",
            verdict_id=None,
            attempt_id=None,
        )

    def where(self) -> str:
        main = self.canonical.ref_value(MAIN)
        names = {self.old: "old", self.cand: "candidate", self.other: "other", self.desc: "descendant"}
        return "missing" if main is None else names.get(main, "unknown")

    def report(self, name: str, kind: str) -> str:
        row = store.get_merge(self.conn, self.merge_id)
        card = store.get_card(self.conn, self.card.id)
        assert row is not None and card is not None
        return f"{name} {kind} {MergeStatus(row.status).value} {CardState(card.state).value} {self.where()}"


def _bare(git: Git, path: Path) -> Canonical:
    """The canonical bare repository, made the manager's way from a one-commit source."""
    src = path.parent / "source"
    src.mkdir()
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "LC_ALL": "C",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_AUTHOR_NAME": "parity",
        "GIT_AUTHOR_EMAIL": "parity@example.invalid",
        "GIT_COMMITTER_NAME": "parity",
        "GIT_COMMITTER_EMAIL": "parity@example.invalid",
    }
    for args in (["init", "-q", "-b", "main"], ["add", "-A"], ["commit", "-qm", "seed"]):
        if args[0] == "add":
            (src / "seed").write_text("seed\n")
        subprocess.run(["git", *args], cwd=src, env=env, check=True, capture_output=True)
    return git.ensure_canonical(src, path, "main")


def commit(w: World, name: str, lock: str, main: str, cas: str, main_after: str) -> str:
    c = w.canonical
    if main == "other":
        w.move_main(w.other)
    if main == "missing":
        assert c.delete_ref(MAIN)
    real = c.update_ref_cas
    if cas == "lost":

        def racing(ref: str, new: str, expected_old: str | None) -> bool:
            w.move_main(w.other)
            return real(ref, new, expected_old)

        c.update_ref_cas = racing  # type: ignore[method-assign]
    elif cas == "failed" and main_after == "old":
        # A stale ref lock: git itself refuses to move main.
        (Path(c.path) / "refs" / "heads" / "main.lock").write_bytes(b"")
    elif cas == "failed":

        def failing(ref: str, new: str, expected_old: str | None) -> bool:
            if main_after == "candidate":
                real(ref, new, expected_old)
            elif main_after == "missing":
                assert c.delete_ref(MAIN)
            else:
                w.move_main(w.other)
            raise GitError(["git", "update-ref"], 1, b"simulated", "update-ref failed")

        c.update_ref_cas = failing  # type: ignore[method-assign]
    try:
        if lock == "busy":
            with c.lock():
                out = mergeq.commit_merge(
                    w.conn, c, merge_id=w.merge_id, candidate=w.candidate(), now=T0, lock_timeout=0.2
                )
        else:
            out = mergeq.commit_merge(w.conn, c, merge_id=w.merge_id, candidate=w.candidate(), now=T0)
        kind = mergeq.OutcomeKind(out.kind).value
    except GitError:
        kind = "raised"
    finally:
        c.update_ref_cas = real  # type: ignore[method-assign]
        (Path(c.path) / "refs" / "heads" / "main.lock").unlink(missing_ok=True)
    return w.report(name, kind)


def recover(w: World, name: str, lock: str, repo: str, main: str, cand: str) -> str:
    c = w.canonical
    if cand == "recorded":
        store.set_merge_status(
            w.conn, w.merge_id, MergeStatus.COMMITTING, candidate_sha=w.cand, expected_old_sha=w.old, now=T0
        )
    else:
        # A COMMITTING row without its candidate. The store refuses to write one, so it is
        # written here directly: a row from outside the store, which recover() still settles.
        with w.conn:
            w.conn.execute(
                "UPDATE merges SET status = ?, candidate_sha = NULL, expected_old_sha = ? WHERE id = ?",
                (MergeStatus.COMMITTING.value, w.old, w.merge_id),
            )
    if main in ("candidate", "descendant"):
        w.move_main(w.cand)
    if main == "descendant":
        w.move_main(w.desc)
    if main == "other":
        w.move_main(w.other)
    if main == "missing":
        assert c.delete_ref(MAIN)
    canonicals = {"R1": c} if repo == "present" else {}
    if lock == "busy":
        with c.lock():
            actions = mergeq.recover(w.conn, canonicals, now=T0, lock_timeout=0.2)
    else:
        actions = mergeq.recover(w.conn, canonicals, now=T0)
    assert len(actions) == 1, actions
    return w.report(name, mergeq.RecoveryKind(actions[0].kind).value)


def main() -> None:
    for line in sys.stdin:
        if not line.strip():
            continue
        name, call, lock, repo, main, cas, main_after, cand = line.split()
        with tempfile.TemporaryDirectory(prefix="orch-parity-") as tmp:
            w = World(Path(tmp))
            try:
                if call == "commit":
                    print(commit(w, name, lock, main, cas, main_after), flush=True)
                elif call == "recover":
                    print(recover(w, name, lock, repo, main, cand), flush=True)
                else:
                    sys.exit(f"unknown call {call!r}")
            finally:
                w.conn.close()


if __name__ == "__main__":
    main()
