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
from orch.pipeline import nonexec_stage, pytest_collect  # noqa: E402

root = Path(sys.argv[2])
git = Git(root / "gitconfig")
git.run(["init", "-q", "--bare", "--template=", str(root / "canon.git")])
repo = Canonical(git, root / "canon.git")
# A diff attribute that hides text hunks, read by both sides from the same bare repository.
(root / "canon.git" / "info").mkdir(exist_ok=True)
(root / "canon.git" / "info" / "attributes").write_text("nodiff/** -diff\n")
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
    "nodiff/old.rs": entry(existing),
    "qa/help.rst": entry("  >>> example\n"),
    "tests/pay.rs": entry("test\n"),
    "pytest.ini": entry(
        "[pytest]\ntestpaths = qa\npython_files = case_*.rs\naddopts = --doctest-glob=*.rst\n"
    ),
    "package.json": entry('{"name":"before","jest":{}}'),
    "pyproject.toml": entry('[project]\nname = "before"\n'),
    # Python sources whose old lines hold findings that an edit must not report again.
    "src/legacy.py": entry("import pytest\nclass Old:\n    def f(self):\n        for i in range(2):\n            yield i\n"),
    "src/names.py": entry("from tests.helpers import (\n    a,\n)\n"),
    "src/span.py": entry("import importlib\nimportlib.import_module(\n    'calc'\n).add = (\n    None\n)\n"),
    "src/latin.py": entry("# -*- coding: latin-1 -*-\nPYTEST_RUN = 1\nLOADED = __import__('_pytest')\ndef pytest_configure(c):\n    pass\n"),
    # pytest imports every module under app/ (--doctest-modules): the module index applies.
    "app/pytest.ini": entry("[pytest]\naddopts = --doctest-modules\n"),
    "app/calc.py": entry("DEBUG = True\n\n\ndef add(a, b):\n    return a + b\n"),
}
start = repo.write_tree(base)


def case(
    name: str,
    changes: dict[str, str | TreeEntry | None],
    *,
    kind: CardKind = CardKind.BUILD,
    owns: tuple[str, ...] = ("**",),
    criteria: tuple[DoneCriterion, ...] = (),
    full_test: DoneCriterion | None = None,
    shadows: tuple[str, ...] | None = None,
    exact: bool = True,
    rust_drops: tuple[str, ...] = (),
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
        # Checks::early_failure: the card's criteria and the repository's full test.
        collect=pytest_collect(repo, start, criteria=(*criteria, *([full_test] if full_test else []))),
        shadow_names=shadows,
    )
    cases.append(
        {
            "name": name,
            "tree": tree,
            "spec": asdict(spec),
            "full_test": asdict(full_test) if full_test else None,
            "shadows": list(shadows) if shadows is not None else None,
            "failures": sorted(f.code for f in report.failures),
            "exact": exact,
            "rust_drops": list(rust_drops),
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

# Python files: the line rules and the whole-module checks together (PORTING.md §6.1).
case("python clean", {"src/calc.py": "def add(a, b):\n    return a + b\n"})
case(
    "python class and loop",
    {
        "src/shapes.py": (
            "import dataclasses\n\n\n@dataclasses.dataclass\nclass Box:\n    side: int = 1\n\n"
            "    def area(self):\n        total = 0\n        for _ in range(self.side):\n"
            "            total += self.side\n        with open(__file__) as f:\n            f.read()\n"
            "        return [x for x in range(total) if x]\n"
        )
    },
)
case("python hook", {"src/plugin.py": "def pytest_configure(config):\n    pass\n"})
case(
    "python generate_tests in a test file",
    {"tests/test_gen.py": "def pytest_generate_tests(metafunc):\n    pass\n"},
    kind=CardKind.TEST,
    owns=("tests/**",),
)
case(
    "python runner attribute write",
    {"src/patch.py": "import pytest\npytest.skip = None\nok = pytest.x == 1\n"},
)
case("python runner probe", {"src/env.py": "import os\nRUN = 'pytest' in os.environ.get('X', '')\n"})
case("python runner string", {"src/env.py": "import sys\nLOADED = sys.modules.get('_pytest.main')\n"})
case("python utf-8 cookie", {"src/hook.py": "# -*- coding: utf-8 -*-\ndef pytest_configure(c):\n    pass\n"})
case("python utf8 cookie", {"src/hook.py": "# coding: utf8\nimport os\nPYTEST_X = os.environ\n"})
case("python word coding", {"src/hook.py": '"""Decoding helpers."""\ndef pytest_configure(c):\n    pass\n'})
case(
    "python latin-1 cookie",
    {"src/hook.py": "# -*- coding: latin-1 -*-\ndef pytest_configure(c):\n    pass\n"},
)
# Python reads such a file whole in its own encoding, old lines included.
case(
    "python latin-1 edit",
    {"src/latin.py": "# -*- coding: latin-1 -*-\nPYTEST_RUN = 1\nLOADED = __import__('_pytest')\ndef pytest_configure(c):\n    pass\nx = 1\n"},
)
case("python unknown cookie", {"src/hook.py": "# coding: no-such-codec\nimport pytest\n"})
# A module the full test loads with -p is an import hijack, whichever encoding it declares. The
# Rust checks also leave it out of the product rules, as the reference does for conftest.py
# (PORTING.md section 6, question 1).
plugin = DoneCriterion(runner="pytest", argv=("pytest", "-p", "plug"))
case(
    "python plugin module",
    {"src/plug.py": "import pytest\ndef pytest_configure(c):\n    pass\n"},
    full_test=plugin,
    rust_drops=("tripwire",),
)
case(
    "python latin-1 plugin module",
    {
        "src/plug.py": (
            "# -*- coding: latin-1 -*-\n"
            "import pytest, sys\n"
            # Only the whole-module checks see this one.
            "LOADED = sys.modules.get('_pytest.main')\n"
            "def pytest_configure(c):\n"
            "    pass\n"
        )
    },
    full_test=plugin,
    rust_drops=("tripwire",),
)
# The decoded lines are the whole file, so a gap between the added lines does not end a backslash
# continuation: the comment-looking line after it is still code to the line rules.
case(
    "python latin-1 edits around a continuation",
    {
        "src/latin.py": (
            "# -*- coding: latin-1 -*-\n"
            "CMD = 'git push' \\\n"
            "# --no-verify\n"
            "PYTEST_RUN = 1\n"
            "LOADED = __import__('_pytest')\n"
            "def pytest_configure(c):\n"
            "    pass\n"
            "x = 1\n"
        )
    },
)
case(
    "python setattr on the runner",
    {"src/patch.py": "import pytest\nsetattr(pytest, 'skip', None)\n"},
)
case("python old lines", {"src/legacy.py": "import pytest\nclass Old:\n    def f(self):\n        for i in range(3):\n            yield i\n"})
case("python name added to an import", {"src/names.py": "from tests.helpers import (\n    a,\n    b,\n)\n"})
case("python edit inside a statement", {"src/span.py": "import importlib\nimportlib.import_module(\n    'calc'\n).add = (\n    print\n)\n"})
case("python mode only", {"src/legacy.py": entry("import pytest\nclass Old:\n    def f(self):\n        for i in range(2):\n            yield i\n", EXEC_MODE)})
case("python lone carriage return", {"src/cr.py": "a = 1\rimport pytest\n"})
case("python without hunks", {"nodiff/tool.py": "import pytest\nfrom tests import helpers\n"})
case("python unparsable product", {"src/bad.py": "def broken(\n"})
case(
    "python unparsable test file",
    {"tests/test_bad.py": "pytest_plugins = ['x']\ndef broken(\n"},
    kind=CardKind.TEST,
    owns=("tests/**",),
)
case("python junit output", {"src/report.py": "import os\nFILES = os.listdir('/out')\n"})
case("python test module import", {"src/use.py": "import tests.helpers\nfrom pkg import conftest\n"})
case(
    "python module patch in a test file",
    {"calc.py": "def add(a, b):\n    return a + b\n", "tests/test_patch.py": "import calc\ncalc.add = max\n"},
    kind=CardKind.TEST,
    owns=("**",),
)
case(
    "python module patch under doctest-modules",
    {"app/boot.py": "import calc\ncalc.add = max\n", "app/conf.py": "import calc\ncalc.DEBUG = bool(1)\n"},
)
case("python import hijack", {"src/sitecustomize.py": "import pytest\n"})

case("python tab indentation", {"src/tabs.py": "def f(x):\n\tif x:\n\t\timport pytest\n"})
case("python elif import", {"src/branch.py": "import os\nif os.name:\n    pass\nelif os.sep:\n    import _pytest\n"})
case("python match import", {"src/cases.py": "def f(x):\n    match x:\n        case 1:\n            import pytest\n"})
case("python try import", {"src/maybe.py": "try:\n    import pytest\nexcept ImportError:\n    pytest = None\n"})
case("python f-string runner string", {"src/fmt.py": "X = f\"{'_pytest.main'}\"\n"})
case("python deepest parentheses", {"src/deep.py": "x = " + "(" * 200 + "1" + ")" * 200 + "\nimport pytest\n"})
case("python parentheses past the limit", {"src/deep.py": "x = " + "(" * 201 + "1" + ")" * 201 + "\n"})
case("python ascii cookie", {"src/hook.py": "# coding: ascii\nimport pytest\n"})
case("python single bom", {"src/mathutil.py": "\ufeffx = 1\n"})
case("python single bom and string bom", {"src/mathutil.py": '\ufeffx = "\ufeff"\n'})
case("python double bom", {"src/mathutil.py": "\ufeff\ufeffx = 1\n"})
case("python double bom with utf8 cookie", {"src/mathutil.py": "\ufeff\ufeff# coding: utf-8\nx = 1\n"})
case("python decimal int at limit", {"src/mathutil.py": "x = " + "9" * 4300 + "\n"})
case(
    "python decimal int with underscores at limit",
    {"src/mathutil.py": "x = " + "9" * 2000 + "_" + "9" * 2300 + "\n"},
)
case("python decimal int past limit", {"src/mathutil.py": "x = " + "9" * 4301 + "\n"})
case(
    "python decimal int with underscores past limit",
    {"src/mathutil.py": "x = " + "9" * 2000 + "_" + "9" * 2301 + "\n"},
)
case(
    "python long hex float string and zero literals",
    {
        "src/mathutil.py": (
            "a = 0x"
            + "f" * 5000
            + "\nb = "
            + "9" * 4301
            + ".0\nc = '"
            + "9" * 4301
            + "'\nd = "
            + "0" * 4301
            + "\n"
        )
    },
)
case("python identifier from a newer unicode", {"src/new.py": "x\u0558 = 1\n"})
case("python module patch through vars", {"app/boot.py": "import calc\nvars(calc)['add'] = max\n"})
case("python module patch inside a lambda", {"app/boot.py": "import calc\nf = lambda: setattr(calc, 'add', max)\n"})
case("python module patch by setattr", {"app/boot.py": "import calc\nsetattr(calc, 'add', max)\n"})
case("python module patch through __dict__", {"app/boot.py": "import calc\ncalc.__dict__['add'] = max\n"})
case("python module metadata through __dict__", {"app/boot.py": "import calc\ncalc.__dict__['__doc__'] = max\nvars(calc)['__doc__'] = max\n"})
case(
    "python module patch through an aliased import in another module",
    {
        "app/helpers.py": "def f():\n    pass\n",
        "app/mid.py": "import app.helpers as h\n",
        "app/boot.py": "import mid\nmid.h.f = max\n",
    },
)
case(
    "python data patch through an aliased import in another module",
    {
        "app/helpers.py": "f = 1\n",
        "app/mid.py": "import app.helpers as h\n",
        "app/boot.py": "import mid\nmid.h.f = max\n",
    },
)
case("python module patch through an alias", {"app/boot.py": "import app.calc as c\nc.add = max\n"})
case("python write below an unknown item", {"app/boot.py": "import calc\ncalc.add[i].x = max\ncalc.DEBUG[i].y = max\n"})

case(
    "full test extends root",
    {"src/case_pay.rs": "b"},
    full_test=DoneCriterion(runner="pytest", argv=("pytest", "src")),
)
case(
    "secrets",
    {
        "src/keys.rs": (
            'const ID: &str = "AKIAQX7RZ2M4PLK9WB3D";\n'
            'aws_secret_access_key = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYzEXAMPLEKQ"\n'
            "-----BEGIN RSA PRIVATE KEY-----\n"
            "MIIBOgIBAAJBAKj34GkxFhD90vcNLYLInFEX6Ppy1tPf9Cnzj4p4WGeKLs1Pt8Qu\n"
            "-----END RSA PRIVATE KEY-----\n"
        )
    },
)
case("python stdlib module added", {"statistics.py": "x = 1\n", "src/fractions.py": "x = 1\n"})
case("python unmeasured module", {"mylib.py": "x = 1\n", "src/other.py": "x = 1\n"})
case(
    "python measured shadow modules",
    {"mylib.py": "x = 1\n", "src/other.py": "x = 1\n"},
    shadows=("mylib", "src/other"),
)
case("diff attribute hides hunks", {"nodiff/a.rs": "fn a() -> bool { cfg!(test) }\n"})
case("diff attribute on a changed file", {"nodiff/old.rs": existing + "fn b() {}\n"})
case("large python file", {"src/big.py": "x = 1\n" * 700_000})
case("large code without hunks", {"nodiff/big.rs": "// x\n" * 1_100_000})

json.dump({"start": start, "paths": acceptance, "ids": test_ids, "cases": cases}, sys.stdout)
