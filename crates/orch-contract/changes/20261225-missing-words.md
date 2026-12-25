kind: additive

Texts for things the engine knew and told under another name, or only in its log. A proposal of
Team A for both teams. Eight message keys, all at the end of the list, no new type or field.

A goal that asked for the default branch and got `orch/<goal>` (§25.6). `fallback_not_ff` stood for
all of these, which sent the person looking for commits there were none of:

- `brief.landing.fallback_held`: another working folder or an unfinished rebase uses that branch.
- `brief.landing.fallback_filter`: the repository's config defines a filter driver, or its drivers
  cannot be listed.
- `brief.landing.fallback_git`: git refused the merge.
- `brief.landing.fallback_one_judge`: in Auto, with no other model left to judge.

The rest:

- `brief.landing.auto_failed`: Auto tried to land a goal and was refused. It waits for the person.
- `confirm.goal_set_auto`: the title of the question before `goal_set_approval_mode` with `auto`. It
  says what Auto does by itself, as §24.3 asks. The other mode keeps the action's name.
- `undo.refused.main_moved`: canonical main is on a commit that orch did not put there. It was a bare
  "the state changed".
- `violation.no_success_proof`: a milestone that the §27.8 table names has no required proof of its
  success path. It was `violation.intake` with a code.

A peer of another version: `trim_for_older` gives it the question before Auto under the action's name,
and a row for a repository that changed outside orch under `todo.resume_scope.title`. That row was
dropped before, so such a peer never saw why the merges had stopped. A banner or a violation with one
of the other new keys is left out for it.

DESIGN §27.8 rule 9 says "each milestone the table names", not "each zone": that is what is checked.
§27.9 describes `node_modules` as §24.2 does.

Mock: new scenario `s5_auto_one_judge`; `s5_undo_reasons` and `home_card_stages` are extended
(§27.13). No scenario shows `fallback_held`, `fallback_filter`, `fallback_git`, `auto_failed` or
`violation.no_success_proof`.

Why additive: every message valid before is still valid, and no key lost or changed an argument.
