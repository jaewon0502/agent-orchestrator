"""The person's side of the manager (DESIGN §2.1, §11, §18, §18.1, §19.3).

- ``protocol``: versioned JSON-lines messages of the human socket.
- ``server``: the human socket (0700 dir, 0600 socket, peer checks, identity flow).
- ``client``: what the `orch` CLI uses to talk to it, plus the Enter confirmation.
- ``identity``: interpretation H in its P1a form, a short code shown on the
  controlling terminal and typed back (§0 H, §14 P1a).
- ``wordtable``: the P1a input-box word table (§18.1 step 1).
- ``render``: the minimal home screen and `orch status` (§18 P1a 최소판).

Nothing here writes the DB. The manager owns every write (§2.2).
"""
