#!/usr/bin/env bash
# P0 verification: lint + the free test suite. Never calls a paid CLI turn;
# paid conformance checks run only through `orch-p0 checks run --kind paid --confirm-paid-tests`.
set -euo pipefail
cd "$(dirname "$0")"
command -v ruff >/dev/null || { echo "ruff not found" >&2; exit 1; }
command -v pytest >/dev/null || { echo "pytest not found" >&2; exit 1; }
ruff check src tests
pytest -q
