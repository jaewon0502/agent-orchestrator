#!/usr/bin/env bash
# P0 verification: lint, the Rust merge-queue model (model/) and the free test suite.
# Never calls a paid CLI turn;
# paid conformance checks run only through `orch-p0 checks run --kind paid --confirm-paid-tests`.
# Tests run file by file on parallel pytest processes (scripts/test_parallel.py);
# ORCH_SERIAL_TESTS=1 runs the plain serial `pytest -q -rs` instead (-rs lists each skipped
# test with its reason, as the parallel summary groups them). Arguments go to either.
# Run it in a plain terminal (or an agent session with full access): some tests bind Unix
# sockets, call ps and use process groups, which an agent sandbox may refuse.
set -euo pipefail
cd "$(dirname "$0")"
# The versions CI pins (.github/workflows/ci.yml); a mismatch is a warning, not a failure.
RUFF_PIN="0.17.6"
PYTEST_PIN="9.2.0"
python3 - <<'PY' || exit 1
import sys
if sys.version_info < (3, 12):
    sys.exit(f"python3 is {sys.version.split()[0]}; orch needs Python 3.12 or newer "
             "(the macOS command line tools ship 3.9). Put a newer python3 first on PATH.")
PY
command -v ruff >/dev/null || { echo "ruff not found (CI uses ruff $RUFF_PIN: uvx ruff@$RUFF_PIN)" >&2; exit 1; }
# The merge-queue model is a check, not an extra: once model/ exists a missing cargo fails here
# with the reason instead of skipping the model quietly.
if [ -f model/Cargo.toml ] && ! command -v cargo >/dev/null; then
  echo "cargo not found: model/ (the merge-queue model, std-only Rust) runs in every verify." >&2
  echo "Install Rust (https://rustup.rs, or 'brew install rust'), then run ./verify.sh again." >&2
  exit 1
fi
if command -v pytest >/dev/null; then
  PYTEST=(pytest)
elif python3 -m pytest --version >/dev/null 2>&1; then
  PYTEST=(python3 -m pytest)
else
  echo "pytest not found (CI uses pytest $PYTEST_PIN)" >&2
  exit 1
fi
ruff_v="$(ruff --version | awk '{print $2}')"
pytest_v="$("${PYTEST[@]}" --version 2>&1 | awk '{print $2}')"
[ "$ruff_v" = "$RUFF_PIN" ] || echo "warning: ruff $ruff_v here, CI pins $RUFF_PIN" >&2
[ "$pytest_v" = "$PYTEST_PIN" ] || echo "warning: pytest $pytest_v here, CI pins $PYTEST_PIN" >&2
ruff check src tests scripts
# Exhaustive model of the merge commit and crash recovery (model/src/lib.rs).
if [ -f model/Cargo.toml ]; then
  cargo test --quiet --manifest-path model/Cargo.toml
else
  echo "note: model/Cargo.toml is not in this tree yet, so the merge-queue model did not run" >&2
fi
if [ "${ORCH_SERIAL_TESTS:-0}" = 1 ]; then
  "${PYTEST[@]}" -q -rs "$@"
else
  python3 scripts/test_parallel.py --pytest "${PYTEST[*]}" "$@"
fi
