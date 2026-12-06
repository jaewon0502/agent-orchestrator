#!/usr/bin/env bash
# P0 verification: lint + the free test suite. Never calls a paid CLI turn;
# paid conformance checks run only through `orch-p0 checks run --kind paid --confirm-paid-tests`.
# Tests run file by file on parallel pytest processes (scripts/test_parallel.py);
# ORCH_SERIAL_TESTS=1 runs the plain serial `pytest -q -rs` instead (-rs lists each skipped
# test with its reason, as the parallel summary groups them). Arguments go to either.
set -euo pipefail
cd "$(dirname "$0")"
command -v ruff >/dev/null || { echo "ruff not found" >&2; exit 1; }
if command -v pytest >/dev/null; then
  PYTEST=(pytest)
elif python3 -m pytest --version >/dev/null 2>&1; then
  PYTEST=(python3 -m pytest)
else
  echo "pytest not found" >&2
  exit 1
fi
ruff check src tests scripts
if [ "${ORCH_SERIAL_TESTS:-0}" = 1 ]; then
  "${PYTEST[@]}" -q -rs "$@"
else
  python3 scripts/test_parallel.py --pytest "${PYTEST[*]}" "$@"
fi
