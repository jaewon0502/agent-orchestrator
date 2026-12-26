kind: additive

`SCREENS_SHOW_FOLDERS` is `true`: the screens of this version show what `20261226-part-folders.md`
asked for before the value may change. No type, field, key or message changes with it.

- Screen 1 names the folder of every check and package that is in one, also while the page is
  folded, and its Enter confirms only after all of these rows were on the screen. It counts the full
  tests that the person took out apart from those that run, and names them.
- The engine now sends a design in folders to a screen of this version, and takes its
  `blueprint_confirm`, `launch_now` and `launch_seed_only`.
- This note makes a new contract version. A screen built before it has an older one, also if it
  knows the fields, and stays under the rules of that note: it is not sent such a design and cannot
  confirm or start it.

It lands with those screens or after them, never before. Alone it would let a person confirm
folders that the page does not show.

A design that Auto confirmed was read by nobody, as `20261226-part-folders.md` allows. Screen 3 names
the folders of the checks that run as well, and a person's `launch_now` and `launch_seed_only` go out
only after all of that row was on the screen. The automatic start, which nobody presses, does not wait
for it.

An engine that does not run folders yet still prepares no such design: its preparation fails, as
before. This note does not change what an engine makes or runs.

Why additive: every message valid before is still valid, and an older peer is sent what it was sent.
