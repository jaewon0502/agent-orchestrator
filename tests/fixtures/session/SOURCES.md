# session fixtures: sources

Fixtures for `src/orch/session.py` (DESIGN §14 P0, §16.8, §16.9). Nothing here
is a recording; no real `claude` or `agy` binary is started by these tests.

| File | What |
|---|---|
| `lease_child.py` | A fake commander child. It reads the lease token from the inherited fd (`orch.session.read_handed_token`), prints only the token's sha256 and whether the fd and env var are gone, then `exec`s `tests/fakes/fake_cli.py`. Used to show the token reaches the child through the fd and nowhere else (§16.9 "토큰은 ... 상속된 파일 기술자로 한 번만 넘긴다"). |

The init lines for the fake, Claude and agy commanders are built inside
`tests/test_session.py` because they must carry each test's own `cwd`. Their
shapes follow `tests/fixtures/claude/synthetic_commander_init_ok.jsonl` and
`tests/fixtures/agy/synthetic_r1_normal.jsonl` (both synthetic, P0-CONFIRM).
The agy MCP tool spelling `mcp_orch_<tool>` is a guess from binary strings
(P0-CONFIRM in `orch/mcp/tools.py`).
