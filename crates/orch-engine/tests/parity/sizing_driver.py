"""Python side of the sizing parity test (crates/orch-engine/tests/sizing_parity.rs).

Builds seeded cases and prints, as JSON, each with the frozen reference's answer:
- path classes: tokens, sensitive class, dependency manifest, public API path;
- ``pyproject_dependency_change`` on pairs of pyproject.toml texts;
- ``actual_size`` on generated numstats, extra paths, acceptance globs, file texts and
  thresholds, with ``effective_size`` and ``raise_note_ko`` for a planned size;
- the Korean labels the reasons use, so the Rust test renders the same sentences.

Usage: python3 -I sizing_driver.py <repository>/src
"""

from __future__ import annotations

import json
import random
import sys

if sys.version_info < (3, 12):  # noqa: UP036 (the python3 on PATH may be older)
    sys.exit(f"python3 is {sys.version.split()[0]}; the orch reference needs Python 3.12 or newer")
if len(sys.argv) != 2:
    sys.exit(__doc__)
sys.path.insert(0, sys.argv[1])

from orch import protected, sizing  # noqa: E402
from orch.gitops import NumStat  # noqa: E402
from orch.model import Size  # noqa: E402

rng = random.Random(20261213)

DIRS = [
    "",
    "src",
    "src/auth",
    "lib/AuthService",
    "billing_api",
    "app/paymentGateway",
    "db/migrations",
    "alembic/versions",
    ".github/workflows",
    ".github",
    ".GitHub/ISSUE_TEMPLATE",
    ".circleci",
    "tests",
    "tests/acc",
    "pkg/oauth2",
    "authors",
    "x/SSOConfig",
    "proto",
    "requirements",
    "docs/contracts",
    ".claude",
    "a/b",
    "été/Authé",
]
NAMES = [
    "main.py",
    "__init__.py",
    "types.pyi",
    "index.d.ts",
    "index.ts",
    "INDEX.JS",
    "index.mjs",
    "api.proto",
    "openapi.yaml",
    "swagger.json",
    "schema.graphql",
    "package.json",
    "Package.JSON",
    "package-lock.json",
    "yarn.lock",
    "Cargo.toml",
    "cargo.lock",
    "go.mod",
    "requirements.txt",
    "requirements-dev.txt",
    "base.txt",
    "constraints.txt",
    "pylock.dev.toml",
    "x.gemspec",
    "pyproject.toml",
    "PyProject.toml",
    "setup.py",
    "Gemfile",
    ".env",
    ".env.local",
    "prod.env",
    "x.ENV",
    "authors.py",
    "authentication.py",
    "AuthorizeUser.ts",
    "checkout.py",
    "Stripe.ts",
    "invoices.sql",
    "migrate.py",
    "0001_init.py",
    "CODEOWNERS",
    "dependabot.yml",
    "ci.yml",
    "conftest.py",
    "pytest.ini",
    "CLAUDE.md",
    "README.md",
    "logo.png",
    "x2Yauth.py",
    "myAuthz.go",
    "straße.py",
]


def hx(b: bytes | None) -> str | None:
    return None if b is None else b.hex()


PLAIN = ["src/a.py", "src/b.py", "lib/c.rs", "docs/d.md", "app/e.ts", "f.txt", "g/h/i.go", "src/A.py"]


def path(plain: bool = False) -> str:
    if plain and rng.random() < 0.9:
        return rng.choice(PLAIN)
    d, n = rng.choice(DIRS), rng.choice(NAMES)
    return f"{d}/{n}" if d else n


classes = []
for _ in range(3000):
    pth = path()
    classes.append(
        [
            pth,
            sizing._tokens(pth),
            sizing.sensitive_class(pth),
            sizing.is_dependency_manifest(pth),
            sizing.is_public_api_path(pth),
        ]
    )

DEP_PARTS = [
    '[project]\ndependencies = ["a>=1"]\n',
    '[project]\ndependencies = ["a>=2"]\n',
    '[project]\nname = "x"\ndependencies = ["a>=1"]\n',
    '[project]\nname = "y"\n',
    '[project.optional-dependencies]\ndev = ["b"]\n',
    '[dependency-groups]\ntest = ["pytest"]\n',
    '[build-system]\nrequires = ["setuptools"]\n',
    '[tool.poetry.dependencies]\npython = "^3.12"\n',
    '[tool.poetry]\nname = "x"\n',
    '[tool.poetry.group.dev.dependencies]\nb = "1"\n',
    '[tool.uv]\ndev-dependencies = ["c"]\n',
    "[tool.uv]\n",
    '[tool.uv]\nindex-url = "x"\n',
    '[tool.uv]\nindex-url = "y"\n',
    "[tool]\nuv = 1\n",
    '[tool.pdm]\ndev-dependencies = { d = ["e"] }\n',
    '[tool.pdm]\nversion = { source = "scm" }\n',
    "[tool.hatch.envs.default]\ndependencies = [1]\n",
    "[tool.hatch.envs.default]\ndependencies = [1.0]\n",
    "[tool.hatch]\nx = 1\n",
    "[tool.ruff]\nline-length = 100\n",
    "[tool.ruff]\nline-length = 110\n",
    '[tool.pytest.ini_options]\naddopts = "-q"\n',
    '[tool.pytest.ini_options]\naddopts = "-x"\n',
    "tool = 3\n",
    'project = "x"\n',
    "[tool.poetry]\ndependencies = 1\n",
    "[tool.poetry]\ndependencies = true\n",
]


def toml_text() -> bytes | None:
    r = rng.random()
    if r < 0.08:
        return None
    if r < 0.12:
        return rng.choice([b"[tool", b"x = ", b"\xff\xfe", b"a = 1\na = 2\n"])
    parts = rng.sample(DEP_PARTS, rng.randrange(0, 4))
    text = "".join(parts)
    try:
        import tomllib

        tomllib.loads(text)
    except Exception:  # noqa: BLE001 (duplicate tables: fall back to one part)
        text = parts[0] if parts else ""
    return text.encode()


def json_text() -> bytes | None:
    r = rng.random()
    if r < 0.08:
        return None
    return rng.choice(
        [
            b'{"name": "x"}',
            b'{"name": "y"}',
            b'{"jest": {"a": 1}}',
            b'{"jest": {"a": 1.0}}',
            b'{"babel": []}',
            b"[1]",
            b"{",
            b"\xef\xbb\xbf{}",
        ]
    )


dep_changes = []
for _ in range(2000):
    old = toml_text()
    new = old if rng.random() < 0.15 else toml_text()
    dep_changes.append([hx(old), hx(new), sizing.pyproject_dependency_change(old, new)])

ACC = [[], ["tests/acc/**"], ["src/**"], ["**/*auth*"]]
THRESHOLDS = [
    sizing.DEFAULT_THRESHOLDS,
    sizing.SizeThresholds(
        trivial_files=0, trivial_lines=0, small_files=1, small_lines=5, standard_files=2, standard_lines=20
    ),
]
SIZES = list(Size)


def threshold_json(t: sizing.SizeThresholds) -> list[int]:
    return [
        t.trivial_files,
        t.trivial_lines,
        t.small_files,
        t.small_lines,
        t.standard_files,
        t.standard_lines,
    ]


assessments = []
for _ in range(3000):
    plain = rng.random() < 0.5
    numstat = []
    for _ in range(rng.choice([0, 1, 1, 2, 3, 5, 12])):
        if rng.random() < 0.08:
            numstat.append(NumStat(path(plain), None, None))
        else:
            numstat.append(NumStat(path(plain), rng.choice([0, 1, 5, 40, 300]), rng.choice([0, 2, 9, 120])))
    extra = [path(plain) for _ in range(rng.choice([0, 0, 1, 3]))]
    acc = rng.choice(ACC)
    texts = {}
    for p in [n.path for n in numstat] + extra:
        if protected.is_pyproject(p) and rng.random() < 0.8:
            texts[p] = (toml_text(), toml_text())
        elif protected.is_package_json(p) and rng.random() < 0.8:
            texts[p] = (json_text(), json_text())
    t = rng.choice(THRESHOLDS)
    got = sizing.actual_size(numstat, extra, acceptance_paths=acc, pyproject_texts=texts, thresholds=t)
    planned = rng.choice(SIZES)
    untrusted = rng.random() < 0.3
    assessments.append(
        {
            "numstat": [[n.path, n.added, n.deleted] for n in numstat],
            "paths": extra,
            "acceptance": acc,
            "texts": [[k, hx(a), hx(b)] for k, (a, b) in texts.items()],
            "thresholds": threshold_json(t),
            "planned": planned.value,
            "untrusted": untrusted,
            "size": got.size.value,
            "sensitive": got.sensitive,
            "reasons": list(got.reasons_ko),
            "files": got.files,
            "lines": got.lines,
            "binary": list(got.binary_files),
            "deps": list(got.dependency_paths),
            "api": list(got.public_api_paths),
            "sensitive_paths": [[k, v] for k, v in got.sensitive_paths.items()],
            "effective": sizing.effective_size(planned, got, untrusted_inputs=untrusted).value,
            "note": sizing.raise_note_ko(planned, got, untrusted_inputs=untrusted),
        }
    )

json.dump(
    {
        "reason_ko": protected.REASON_KO,
        "constants": {
            "dependency_names": sorted(sizing.DEPENDENCY_NAMES),
            "dependency_globs": list(sizing.DEPENDENCY_GLOBS),
            "public_api_globs": list(sizing.PUBLIC_API_GLOBS),
            "extra_ci_globs": list(sizing.EXTRA_CI_GLOBS),
            "default_thresholds": threshold_json(sizing.DEFAULT_THRESHOLDS),
            "sizes": [
                s.value
                for s in (
                    sizing.DEPENDENCY_SIZE,
                    sizing.PUBLIC_API_SIZE,
                    sizing.BINARY_SIZE,
                    sizing.SENSITIVE_SIZE,
                    sizing.UNTRUSTED_INPUTS_SIZE,
                )
            ],
            "size_order": [s.value for s in sorted(Size, key=lambda s: s.rank)],
        },
        "sensitive_ko": dict(sizing.SENSITIVE_KO),
        "classes": classes,
        "dep_changes": dep_changes,
        "assessments": assessments,
    },
    sys.stdout,
)
