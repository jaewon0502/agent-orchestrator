kind: additive

Expired banners leave the snapshot (`c/contract-reducer-expiry`, DESIGN.md §27.3 `Banner`,
§27.6). `reduce` only upserted a banner by `banner_id` and no event removed one, so every receipt,
briefing and landing banner stayed for the rest of the run. An engine that mirrored the reducer
would grow its snapshot line toward the §27.1 message size limit; one that pruned on its own
would break "snapshot N + events = snapshot N+1".

- After every event, `heartbeat` and the seq-only signals included, `reduce` drops each banner
  whose `expires_at` is at or before the event's `at`. The event's time decides, never a wall
  clock, so the TUI, the Mock and the coupling tests agree. At `expires_at` a banner has expired,
  the boundary of a confirm challenge (§27.13: a confirm passes only before `expires_at`; the
  Python reference drops a challenge when `expires_at <= now`). A banner whose `expires_at` is
  `None` stays until it is sent again.
- `prune_expired_banners(&mut Snapshot, at)` is that rule, public, so the engine applies the same
  code to every snapshot it builds, at the `at` of the snapshot's last event (`seq`; the
  snapshot's own `at` before any event).
- No new event: the engine removes a banner by sending it again with `expires_at` = now, as the
  scenarios already do (`brief_away`, `brief_morning` and `s5_web` after `briefing_mark_read`,
  `s5_undo_goal` after its confirm).
- Why additive: no type, field, enum value or wire format changes, everything that decoded still
  decodes, and every scenario still plays. §27.3 gave `expires_at` no rule, so this sets one where
  there was none. A screen built before this note keeps an expired banner until its next
  snapshot, which is what it drew already. A new major would open the screens read-only against
  an engine one note behind (§27.1) and move all 73 scenarios' `contract_version` for no wire
  change.
- Tests: the contract sample banner expires at `1.0e10` instead of `1.5` (its snapshot's own
  time, so the sample was a snapshot no engine could send). The Mock tests check that the four
  banners above have left the state and that no scenario starts with an expired banner.
  `status_schema.json` does not change (`StatusJson` has no banners).
