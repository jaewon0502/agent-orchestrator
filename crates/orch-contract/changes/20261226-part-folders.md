kind: additive

The contract part of step 1 of the plan for several languages in one repository (PR 474), which
Team B agreed to on 2026-12-25. Two defaulted fields, two types, three optional lists and three
message keys. No engine makes a design in folders yet: the engine part follows.

- `JUnitCheck.cwd` (§27.8) and `PackageSpec.cwd` (§27.9): the folder from the top of the repository,
  `.` when left out. `.` writes no key, so stored designs keep their bytes and their hash. An
  absolute path, `..` and any second spelling of a folder are refused both ways.
- `SuiteLeftOut` and `LeftOutReason` (§27.7): one full test that does not run, with its runner, its
  folder, why (`person`, `tool`, `collect`), the line that says it and when that was last seen.
- `suites_left_out` in `PrepareProgress`, the event `prepare_progress` and `Briefing`: the whole list
  each time. A field left out leaves the list as it was. `None` is "not known", never "none".
- `prepare.detail.suite_left_out{path}`, `prepare.detail.suite_no_tool{tool}`,
  `prepare.detail.suite_no_lockfile{file}`.
- `reduce`: a skipped step without a reason no longer clears `skipped_detail`.
- A JUnit check with `scope=full` that is in `VerificationSpec.checks` and not in `full_test` is one
  the person took out. Checks of another scope are not meant.

## A screen of another version

- A design with a check or a package in a folder is not sent to it. Without the two fields it would
  still have its hash, and a person would confirm a folder the screen does not show. The session has
  `blueprint: null`; the query `blueprint` is answered `bad_version`.
- The engine refuses its `blueprint_confirm`, `launch_now` and `launch_seed_only` for such a design
  with `bad_version` (`error.bad_version`), whatever version and hash they name, and changes nothing.
  The screen words it "This protocol version is unsupported": it has no key that says to update orch.
- A design at the top is sent, confirmed and started as before.
- `goal_set_approval_mode` is not refused. Auto confirms without anybody reading a design, on a
  current screen too.
- The three lists are left out in the snapshot, the event and both queries for briefings.

**Proposal: how a briefing for such a screen says that a check is missing.** `trim_for_older` adds one
entry to `Briefing.items` for each suite of the list: `kind` `suite_left_out`, no target, and
`proof.title.not_run`, which every version has, with `<folder> · <runner>` as its `step`
("worker · go · did not run"). The reason stays behind. Where the list is not known nothing is added,
so no screen reads "0 left out". A current screen gets no such entry and reads the list.

## What an engine that knows no folders does

- `done_criteria` of a card: a check in a folder is `{"part": {"cwd", "runner", "argv"}, "expect"}`.
  The engines before this note ignore a key they do not know, so `cwd` beside `runner` would run at
  the top; without `runner` they refuse the card. `repo:<id>:full_test` stays one object while there
  is one suite at the top and is a list otherwise, which they refuse too. A test holds both forms
  against the reader, whose rules are unchanged.
- This engine can read a design in folders, which one before it could not. It does not start its
  preparation, and an undo counts such a check as one that did not run. It never runs it at the top.

Mock: `s1_web` has two suites, `s2_suites_left_out` and `s2_suites_after_reconnect` are new, and the
briefing of `s5_requirements` has two suites that did not run (§27.13).

Why additive: every message valid before is still valid.
