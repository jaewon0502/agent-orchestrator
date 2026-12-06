"""Fake commander child for the lease hand-off test (DESIGN §16.9). Not a test module.

Reads the token handed over through the inherited fd named by ORCH_LEASE_FD,
prints one line {"type": "lease", "digest": sha256(token), "env_left": bool,
"fd_open": bool} and then becomes tests/fakes/fake_cli.py (same env). The token
itself is never printed. Env: LEASE_CHILD_SRC (path of src/), LEASE_CHILD_FAKE
(path of fake_cli.py).
"""

import hashlib
import json
import os
import sys

sys.path.insert(0, os.environ["LEASE_CHILD_SRC"])

from orch.session import LEASE_FD_ENV, read_handed_token  # noqa: E402

fd_text = os.environ.get(LEASE_FD_ENV)
token = read_handed_token()
fd_open = True
if fd_text is not None:
    try:
        os.fstat(int(fd_text))
    except OSError:
        fd_open = False
line = {
    "type": "lease",
    "digest": hashlib.sha256(token.encode()).hexdigest() if token else None,
    "env_left": LEASE_FD_ENV in os.environ,
    "fd_open": fd_open,
}
sys.stdout.write(json.dumps(line) + "\n")
sys.stdout.flush()
fake = os.environ["LEASE_CHILD_FAKE"]
os.execv(sys.executable, [sys.executable, fake])
