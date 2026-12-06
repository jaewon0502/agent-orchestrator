# Fake CLIs for detection tests

All scripts here are synthetic. They answer only `--version` and help
commands, never contact a network, and hold no secrets. Tests copy them into a
temporary directory before running them.

| Script | Modeled on |
| --- | --- |
| `synthetic_claude` | `claude --version` and `claude --help` of claude 2.1.336, captured 2026-12-05 (version line `2.1.336 (Claude Code)`; Commander-style option list on stdout, exit 0). Only a subset of the options is kept. |
| `synthetic_agy` | `agy --version` and `agy --help` / `agy usage --help` of agy 1.5.24, captured 2026-12-05. Go `flag` style: help text on **stderr** with exit 0, version `1.5.24` on stdout. Unknown flags print `flag provided but not defined` and exit 2. |
| `synthetic_bad_exit` | No vendor. A CLI whose `--help` exits 2 (nonzero exit problem). |
| `synthetic_no_version` | No vendor. A CLI whose `--version` prints no `X.Y.Z` (unparsable version problem). |

The timeout case uses a sleeper script generated inside the test itself, so it
can record the pid of its child and check that the whole process group died.

Replace or extend these with recorded help outputs after each CLI upgrade that
passes conformance (DESIGN §4.7).
