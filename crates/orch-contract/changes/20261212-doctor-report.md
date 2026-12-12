kind: additive

The answer of the read-only query `doctor` (U5, DESIGN.md §22.4, §27.5, §27.10, §27.13,
§27.14). `QUERIES` has had the name since `20261211-contract-ext14.md`, but no type said what it
returns.

- `DoctorReport{at, clis, docker, git_ok, limits, skills, idle_rules, findings}`: when the checks
  ran, the CLI detection (`CliDetect`, as `detect` and `cli_recheck`), Docker (only whether
  competition Docker scoring can be chosen), git, the limit rows with their knowledge level
  (`LimitRow`, §27.3), the personal skills (`PersonalSkill`, as the `skills` query) and the rule
  ids not fired in the last 30 goals (§27.8 rule 16, shown, never deleted). The doctor reports
  CLIs only; an API-key connection without a CLI stays on the settings screen. No isolation
  check (2026-12-09 decision).
- The query is read-only: it returns the last report the engine made, reruns no probe and
  rescans no skill. A fresh report comes from the `orch doctor` command, which alone (with the
  start of `orch`) rescans the personal skills (§24.4). Before `orch doctor` has made a report,
  the query answers as for a missing target (`ClientError::UnknownQuery`, §27.12).
- `DoctorFinding{code, level, subject, message, fix}`: one problem and how to fix it, ordered by
  level (high first), then `DOCTOR_CHECKS`, then `clis`, and never an action. `DOCTOR_CHECKS`
  (`DoctorCheck{code, level, has_fix}`) lists the nine codes the doctor reports, the `Level` each
  always has and whether it carries a fix; `Blocker.code` takes its values from the same list,
  and `agent_terminal` is Blocker-only. `subject` is the CLI's harness for `login_missing`,
  `credential_expiring`, `cli_untested` and `cli_detect_only`, else null. `message` is
  `onboard.check.<code>`; `fix` is `onboard.fix.<code>` (the `Blocker.fix` key) or null for
  `cli_untested`, `cli_detect_only` and `docker_unavailable`. No new message key: both families
  came with `20261212-1-message-keys.md`, and none of their keys takes `text_args`.
- New Mock scenario `doctor_report`.

Every field is a required key (`subject` and `fix` are nullable but present). Nothing that
decoded before changes. `status_schema.json` does not change.
