//! The `control_apply` row (DESIGN.md §27.4, §27.5; change note
//! `20261217-todo-control-apply-ref.md`): the engine reads the control folder's plan, shows its
//! changes and carries the same plan's hash, so a screen confirms the plan the person saw. Files
//! changed after that are refused with `conflict` and come back as the same row with a higher
//! version, their own changes and their own hash.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use orch_contract::text::is_terminal_safe;
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionStatus, ControlApplyRef, DisplayText, Expect,
    Level, MessageKey, TextOrigin, TodoItem, TodoKind, Urgency,
};
use orch_engine::manager::apply::{act, plan};
use orch_engine::uxview::{self, EngineFacts, PendingApply, TodoVersions};
use orch_store::Connection;

const ROUTES: &str = "\
[roles.plan]\nofferings = [{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' }]\n\
[roles.test]\nofferings = [{ harness = 'codex', route = 'codex_chatgpt', model = 'writer', effort = 'high' }]\n\
[roles.build]\nofferings = [{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' }]\n\
[roles.verify]\nofferings = [\n  { harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' },\n  \
{ harness = 'agy', route = 'google_plan', model = 'other' },\n]\n\
[roles.chore]\nofferings = [{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' }]\n";
const ALIASES: &str = "\
[harness.codex.writer]\nmodel = 'test-model'\nvendor = 'openai'\n\
[harness.claude.critic]\nmodel = 'critic-model'\nvendor = 'anthropic'\n\
[harness.agy.other]\nmodel = 'other-model'\nvendor = 'google'\n";

fn folder() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir(dir.path().join("rubrics")).unwrap();
    for (name, text) in [
        ("routes.toml", ROUTES),
        ("aliases.toml", ALIASES),
        ("hosts.toml", "[hosts.mac]\nkind = 'mac'\n"),
        ("policy.toml", ""),
        ("rubrics/default.md", "x\n"),
    ] {
        fs::write(dir.path().join(name), text).unwrap();
    }
    dir
}

fn db() -> Connection {
    let mut db = Connection::open_in_memory().unwrap();
    orch_store::migrate(&mut db).unwrap();
    db
}

fn control_apply(plan_hash: &str) -> ActionRequest {
    let params = ActionParams::ControlApply {
        plan_hash: plan_hash.to_string(),
    };
    ActionRequest {
        request_id: "r1".to_string(),
        action: params.action(),
        item_id: Some("control_apply:all".to_string()),
        target: None,
        params,
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    }
}

/// What the engine answers a confirmed `control_apply` with: its status and error code.
fn answer(db: &mut Connection, dir: &Path, hash: &str, now: f64) -> (ActionStatus, Option<String>) {
    let r = act(db, dir, &control_apply(hash), now).unwrap().unwrap();
    (r.status, r.error.map(|e| e.code.as_str().to_owned()))
}

/// The board's `control_apply` rows, as the next snapshot shows them.
fn rows(db: &Connection, facts: &EngineFacts, versions: &mut TodoVersions) -> Vec<TodoItem> {
    let snap = uxview::snapshot(db, facts, 1_765_400_000.0, versions).unwrap();
    assert!(
        snap.todo
            .fyi
            .iter()
            .all(|i| i.kind != TodoKind::ControlApply),
        "a control_apply row is decided now"
    );
    snap.todo
        .decide_now
        .into_iter()
        .filter(|i| i.kind == TodoKind::ControlApply)
        .collect()
}

fn hash_of(item: &TodoItem) -> &str {
    &item
        .control_apply
        .as_ref()
        .expect("the row carries its plan")
        .plan_hash
}

fn detail(item: &TodoItem) -> Option<&str> {
    item.detail.as_ref().map(DisplayText::text)
}

#[test]
fn the_row_carries_the_plan_it_shows_and_a_plan_changed_since_comes_back_as_a_new_version() {
    let mut db = db();
    let dir = folder();
    let mut facts = EngineFacts::new("run-1", 1.0);
    let mut versions = TodoVersions::new();

    // Nothing applied yet: the whole folder waits, shown with the hash of that same plan.
    let first = plan(&db, dir.path()).unwrap();
    assert!(first.changed && !first.diff_text.is_empty());
    facts.note_plan(Some(&first), 10.0);
    let [row] = rows(&db, &facts, &mut versions).try_into().unwrap();
    assert_eq!(
        (row.item_id.as_str(), row.version, row.created_at),
        ("control_apply:all", 1, 10.0)
    );
    assert_eq!(
        (row.urgency, row.level, row.target.is_none()),
        (Urgency::DecideNow, Level::High, true)
    );
    assert_eq!(row.title.key, MessageKey::TodoControlApplyTitle);
    assert_eq!(
        row.control_apply,
        Some(ControlApplyRef {
            plan_hash: first.hash.clone()
        })
    );
    // Every file is shown, the empty policy.toml too, which the reference's diff leaves out.
    let shown = row.detail.as_ref().unwrap();
    assert_eq!(shown.text(), first.review_text);
    assert!(
        first
            .review_text
            .contains("--- /dev/null\n+++ current/policy.toml\n")
    );
    assert!(!first.diff_text.contains("policy.toml"));
    assert_eq!(
        (shown.origin(), shown.tainted(), shown.truncated()),
        (TextOrigin::Human, false, false)
    );
    let [enter] = row.actions.as_slice() else {
        panic!("one action: {:?}", row.actions);
    };
    assert_eq!(
        (enter.action, enter.key.as_str(), enter.label.key),
        (
            Some(ActionKind::ControlApply),
            "enter",
            MessageKey::ActionControlApplyLabel
        )
    );
    assert_eq!(
        (enter.human_only, enter.needs_confirm, enter.destructive),
        (true, true, false)
    );
    assert!(enter.params.is_empty() && enter.query.is_none() && enter.copy.is_none());

    // Read again unchanged: the same row, the same version.
    facts.note_plan(Some(&plan(&db, dir.path()).unwrap()), 11.0);
    assert_eq!(rows(&db, &facts, &mut versions), std::slice::from_ref(&row));

    // The person confirms the hash they saw, but the files changed meanwhile: nothing is
    // applied.
    fs::write(
        dir.path().join("policy.toml"),
        "[quota]\nhuman_reserve_pct = 30\n",
    )
    .unwrap();
    assert_eq!(
        answer(&mut db, dir.path(), hash_of(&row), 12.0),
        (ActionStatus::Rejected, Some("conflict".to_owned()))
    );
    // The manager reads the folder again: the same row with the new changes and their hash,
    // one version up, still waiting since the files first differed.
    let second = plan(&db, dir.path()).unwrap();
    assert_ne!(second.hash, first.hash);
    facts.note_plan(Some(&second), 13.0);
    let [again] = rows(&db, &facts, &mut versions).try_into().unwrap();
    assert_eq!(
        (again.item_id.as_str(), again.version, again.created_at),
        ("control_apply:all", 2, 10.0)
    );
    assert_eq!(hash_of(&again), second.hash);
    assert_eq!(detail(&again), Some(second.review_text.as_str()));
    assert!(second.review_text.contains("+human_reserve_pct = 30"));

    // The hash the row now carries applies; then nothing waits.
    assert_eq!(
        answer(&mut db, dir.path(), hash_of(&again), 14.0),
        (ActionStatus::Done, None)
    );
    let applied = plan(&db, dir.path()).unwrap();
    assert!(!applied.changed);
    facts.note_plan(Some(&applied), 15.0);
    assert!(rows(&db, &facts, &mut versions).is_empty());

    // A later edit waits from when it was found, and its row goes on from its last version.
    fs::write(
        dir.path().join("policy.toml"),
        "[quota]\nhuman_reserve_pct = 50\n",
    )
    .unwrap();
    let third = plan(&db, dir.path()).unwrap();
    facts.note_plan(Some(&third), 16.0);
    let [later] = rows(&db, &facts, &mut versions).try_into().unwrap();
    assert_eq!((later.version, later.created_at), (3, 16.0));
    assert_eq!(hash_of(&later), third.hash);

    // Files that cannot be applied give no plan, and no row to confirm.
    facts.note_plan(None, 17.0);
    assert!(rows(&db, &facts, &mut versions).is_empty());
}

#[test]
fn a_plan_that_changes_only_line_breaks_shows_the_file_and_the_change() {
    let mut db = db();
    let dir = folder();
    let mut facts = EngineFacts::new("run-1", 1.0);
    let mut versions = TodoVersions::new();
    let first = plan(&db, dir.path()).unwrap();
    assert_eq!(
        answer(&mut db, dir.path(), &first.hash, 10.0),
        (ActionStatus::Done, None)
    );

    // The rubric's last line break goes. The reference's diff shows nothing; the row names the
    // file and shows what went, so a screen can send the confirmation (§27.4).
    fs::write(dir.path().join("rubrics/default.md"), "x").unwrap();
    let second = plan(&db, dir.path()).unwrap();
    assert!(second.changed && second.diff_text.is_empty());
    facts.note_plan(Some(&second), 11.0);
    let [row] = rows(&db, &facts, &mut versions).try_into().unwrap();
    assert_eq!(
        detail(&row),
        Some(
            "--- applied/rubrics/default.md\n+++ current/rubrics/default.md\n@@ -1 +1 @@\n\
             -x\n+x\n\\ No newline at end of file\n"
        )
    );
    assert_eq!((row.version, hash_of(&row)), (1, second.hash.as_str()));

    // A line ending with a carriage return shows it written out, as a screen strips it.
    fs::write(dir.path().join("rubrics/default.md"), "x\r\n").unwrap();
    let third = plan(&db, dir.path()).unwrap();
    facts.note_plan(Some(&third), 12.0);
    let [again] = rows(&db, &facts, &mut versions).try_into().unwrap();
    assert_eq!(
        detail(&again),
        Some(
            "--- applied/rubrics/default.md\n+++ current/rubrics/default.md\n@@ -1 +1 @@\n-x\n+x\\r\n"
        )
    );
    assert_eq!((again.version, hash_of(&again)), (2, third.hash.as_str()));

    // The hash shown before is refused, the one shown now applies, and then nothing waits.
    assert_eq!(
        answer(&mut db, dir.path(), &second.hash, 13.0),
        (ActionStatus::Rejected, Some("conflict".to_owned()))
    );
    assert_eq!(
        answer(&mut db, dir.path(), &third.hash, 14.0),
        (ActionStatus::Done, None)
    );
    facts.note_plan(Some(&plan(&db, dir.path()).unwrap()), 15.0);
    assert!(rows(&db, &facts, &mut versions).is_empty());
}

#[test]
fn files_that_differ_only_where_a_screen_changes_text_still_look_different() {
    let mut db = db();
    let dir = folder();
    let mut facts = EngineFacts::new("run-1", 1.0);
    let mut versions = TodoVersions::new();
    let rubric = dir.path().join("rubrics/default.md");
    // Team B (#239): a written-out escape and the character it names, a tab and a space, a
    // character a screen drops, a space other than U+0020, a composed and a decomposed letter.
    let cases = [
        ("x\\r\n", "x\r\n"),
        ("x\r\n", "x\\r\n"),
        ("x\\u{1b}\n", "x\u{1b}\n"),
        ("x\u{1b}\n", "x\\u{1b}\n"),
        ("a\tb\n", "a b\n"),
        ("ab\n", "a\u{200b}b\n"),
        ("a b\n", "a\u{a0}b\n"),
        ("caf\u{e9}\n", "cafe\u{301}\n"),
    ];
    let mut now = 10.0;
    for (before, after) in cases {
        now += 10.0;
        fs::write(&rubric, before).unwrap();
        let applied = plan(&db, dir.path()).unwrap();
        if applied.changed {
            assert_eq!(
                answer(&mut db, dir.path(), &applied.hash, now),
                (ActionStatus::Done, None)
            );
        }
        fs::write(&rubric, after).unwrap();
        let next = plan(&db, dir.path()).unwrap();
        assert!(next.changed, "{before:?} -> {after:?}");
        facts.note_plan(Some(&next), now + 1.0);
        let [row] = rows(&db, &facts, &mut versions).try_into().unwrap();
        assert_eq!(hash_of(&row), next.hash);
        // A screen draws the plan's text as it is, and its two sides differ.
        let shown = detail(&row).unwrap();
        assert!(shown == next.review_text && is_terminal_safe(shown));
        let (_, hunk) = shown.split_once("\n@@ ").expect("a hunk");
        let side = |mark: char| -> Vec<&str> {
            hunk.lines()
                .skip(1)
                .filter_map(|l| l.strip_prefix(mark))
                .collect()
        };
        let (removed, added) = (side('-'), side('+'));
        assert!(
            !removed.is_empty() && !added.is_empty() && removed != added,
            "{before:?} -> {after:?}: {shown}"
        );
    }
}

#[test]
fn a_plan_too_long_to_show_is_cut_and_still_carries_its_hash() {
    let db = db();
    let mut versions = TodoVersions::new();
    let mut facts = EngineFacts::new("run-1", 1.0);
    let hash = "a".repeat(64);
    let long = "+x\n".repeat(1_000);
    facts.pending_apply = Some(PendingApply {
        plan_hash: hash.clone(),
        diff: long.clone(),
        since: 5.0,
        refused: Vec::new(),
    });
    let [row] = rows(&db, &facts, &mut versions).try_into().unwrap();
    assert_eq!(hash_of(&row), hash);
    let shown = row.detail.unwrap();
    assert!(shown.truncated() && long.starts_with(shown.text()));
    assert_eq!(shown.text().chars().count(), 2_000);
    assert_eq!(row.version, 1);
}

#[test]
fn a_plan_is_waiting_only_while_it_changes_something() {
    let db = db();
    let dir = folder();
    let mut facts = EngineFacts::new("run-1", 1.0);
    let first = plan(&db, dir.path()).unwrap();
    facts.note_plan(Some(&first), 10.0);
    assert_eq!(
        facts.pending_apply,
        Some(PendingApply {
            plan_hash: first.hash.clone(),
            diff: first.review_text.clone(),
            since: 10.0,
            refused: Vec::new(),
        })
    );
    // Gone, then found again: a new wait.
    facts.note_plan(None, 11.0);
    assert_eq!(facts.pending_apply, None);
    facts.note_plan(Some(&first), 12.0);
    assert_eq!(facts.pending_apply.as_ref().map(|p| p.since), Some(12.0));
    let mut same = first.clone();
    same.changed = false;
    facts.note_plan(Some(&same), 13.0);
    assert_eq!(facts.pending_apply, None);
}
