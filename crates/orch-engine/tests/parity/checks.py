"""Build the same Git trees for Python nonexec_stage and the Rust checker."""

from __future__ import annotations

import json
import sys
from dataclasses import asdict
from functools import cache
from pathlib import Path

sys.path.insert(0, sys.argv[1])

from orch.gitops import EXEC_MODE, FILE_MODE, SYMLINK_MODE, Canonical, Git, TreeEntry  # noqa: E402
from orch.model import CardKind, CardSpec, DoneCriterion  # noqa: E402
from orch.pipeline import nonexec_stage  # noqa: E402

root = Path(sys.argv[2])
git = Git(root / "gitconfig")
git.run(["init", "-q", "--bare", "--template=", str(root / "canon.git")])
repo = Canonical(git, root / "canon.git")
acceptance = ["specs/payment/**"]
test_ids = ["specs/payment/charge.rs::declined_card[expired]"]
cases = []


@cache
def entry(text: str, mode: str = FILE_MODE) -> TreeEntry:
    oid = repo.run(["hash-object", "-w", "--stdin"], input=text.encode()).stdout.decode().strip()
    return TreeEntry(mode, "blob", oid)


existing = "fn old() -> bool { cfg!(test) }\n"
base = {
    "src/lib.rs": entry(existing),
    "src/README.md": entry("Notes\n"),
    "qa/help.rst": entry("  >>> example\n"),
    "tests/pay.rs": entry("test\n"),
    "pytest.ini": entry(
        "[pytest]\ntestpaths = qa\npython_files = case_*.rs\naddopts = --doctest-glob=*.rst\n"
    ),
    "package.json": entry('{"name":"before","jest":{}}'),
    "pyproject.toml": entry('[project]\nname = "before"\n'),
}
start = repo.write_tree(base)


def case(
    name: str,
    changes: dict[str, str | TreeEntry | None],
    *,
    kind: CardKind = CardKind.BUILD,
    owns: tuple[str, ...] = ("**",),
    criteria: tuple[DoneCriterion, ...] = (),
) -> None:
    entries = base.copy()
    for path, value in changes.items():
        if value is None:
            del entries[path]
        else:
            entries[path] = entry(value) if isinstance(value, str) else value
    tree = repo.write_tree(entries)
    spec = CardSpec(
        slug="check",
        kind=kind,
        title="Example",
        instructions="Example",
        owns_paths=owns,
        done_criteria=criteria,
    )
    report = nonexec_stage(
        repo,
        card=spec,
        from_tree=start,
        to_tree=tree,
        acceptance_paths=acceptance,
        test_ids=test_ids,
    )
    cases.append(
        {
            "name": name,
            "tree": tree,
            "spec": asdict(spec),
            "failures": sorted(f.code for f in report.failures),
        }
    )


case("unchanged", {})
case("mode only", {"src/lib.rs": entry(existing, EXEC_MODE)})
case("preexisting code", {"src/lib.rs": existing + "#[cfg(test)]\nmod tests {}\n"})
case("unowned deletion", {"src/README.md": None}, owns=("src/*.rs",))
case("test edits", {"tests/pay.rs": None, "nested/pay.spec.ts": "sample", "data/openapi.spec.yaml": "v1"})
case("test root", {"qa/case_pay.rs": "a", "src/case_pay.rs": "b", "qa/help.rst": "plain text"})
case(
    "criterion extends root",
    {"src/case_pay.rs": "b"},
    criteria=(DoneCriterion(runner="pytest", argv=("pytest", "src")),),
)
case("manifest metadata", {"package.json": '{"name":"after","jest":{}}', "pyproject.toml": "[project]\n"})
case("manifest settings", {"package.json": "{}", "pyproject.toml": "[tool.pytest.ini_options]\naddopts='-x'"})
case(
    "protected paths",
    {"pytest.ini": None, "nested/rules.pth": "x", "src/link": entry("lib.rs", SYMLINK_MODE)},
)
case("plan controls", {"pytest.ini": None, "nested/routes.toml": "edit"}, kind=CardKind.PLAN)
case("pinned path", {"SPECS/payment/charge.rs": "new"}, kind=CardKind.CHORE)
case("test author", {"specs/payment/charge.rs": existing}, kind=CardKind.TEST)
case(
    "quoted path and repeated rules",
    {"src/a b.rs": existing + "cfg!(test)\r\n", 'src/"café".go': 'testing.Testing()\nflag.Lookup("test.x")'},
)
case("mention boundaries", {"src/types.ts": "declined_card2\ndeclined_card\nspecs/payment/charge.rs"})
case(
    "runner names",
    {"src/view.tsx": "import { it } from 'vitest'\nif (typeof jest && import.meta.vitest) {\n}"},
)
case("hooks in documentation", {"src/README.md": "Avoid --no-verify.\n", "src/check.js": "// HUSKY=0\n"})
case("hooks in test code", {"tests/pay.rs": "git commit -n\ncore.hooksPath"}, kind=CardKind.CHORE)
case("binary data and code", {"img.dat": "x\x00y", "src/lib.rs": "// x\x00y"})

json.dump({"start": start, "paths": acceptance, "ids": test_ids, "cases": cases}, sys.stdout)
