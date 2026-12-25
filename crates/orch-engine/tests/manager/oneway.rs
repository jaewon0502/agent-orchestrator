//! A hard-to-undo change between its gates and its merge (DESIGN.md §25.5 U57).

use orch_contract::{
    ActionParams, ActionRequest, ActionResponse, ActionStatus, ApprovalMode, Briefing, Expect,
    HoldKind, MessageKey, OneWayFlag, OneWayKind, Snapshot, TodoItem, TodoKind,
};
use orch_engine::human::handler::Board;
use orch_engine::uxview::{EngineFacts, briefing};

use super::*;

const SQL: &str = "ALTER TABLE notes ADD COLUMN due DATE;\n";

/// A card that changes a schema, its worker's result and as many checks and verdicts as asked.
fn schema_card(checks: usize) -> (Fixture, Board) {
    let mut spec = chore(CARD);
    spec.size_planned = Size::Trivial;
    spec.owns_paths = vec!["due.sql".into()];
    let mut f = Fixture::with_cards(&[(CARD, spec)]);
    f.changed = one_file(&f.git, "due.sql", SQL.as_bytes());
    f.worker.results.push_back(f.success());
    f.checker.results = vec![CheckResult::Pass; checks].into();
    f.judge.results.push_back(pass());
    let board = Board::new().with_state_root(f._dir.path().join("state"));
    (f, board)
}

fn mode(f: &Fixture, mode: ApprovalMode) {
    f.conn
        .execute("UPDATE goals SET approval_mode = ?", [mode.as_str()])
        .unwrap();
}

/// Go on until nothing is left to do. Every tick has an engine of its own, as after a restart.
fn settle(f: &mut Fixture) {
    for _ in 0..12 {
        if !f.engine().tick().unwrap() {
            return;
        }
    }
    panic!("the manager does not come to rest");
}

fn facts() -> EngineFacts {
    EngineFacts::new("run-1", Fixed.now())
}

/// What the screens get, with the versions the board gave the rows.
fn shown(f: &Fixture, board: &Board) -> Snapshot {
    board.publish(&f.conn, &facts(), Fixed.now()).unwrap();
    let query = uxview::snapshot(&f.conn, &facts(), Fixed.now(), &mut Default::default());
    query.unwrap()
}

fn row(snapshot: &Snapshot, kind: TodoKind) -> Option<TodoItem> {
    let rows = &snapshot.todo.decide_now;
    rows.iter().find(|i| i.kind == kind).cloned()
}

fn press(
    f: &mut Fixture,
    board: &Board,
    id: &str,
    item: &str,
    params: ActionParams,
) -> ActionResponse {
    let request = ActionRequest {
        request_id: id.into(),
        action: params.action(),
        item_id: (!item.is_empty()).then(|| item.to_owned()),
        target: None,
        params,
        expect: Expect {
            snapshot_seq: None,
            item_version: (!item.is_empty()).then_some(1),
            blueprint: None,
            merge_id: None,
        },
    };
    board
        .answer(&mut f.conn, &facts(), &request, 0, Fixed.now())
        .unwrap()
}

fn approve() -> ActionParams {
    ActionParams::OneWayApprove {
        card_id: CARD.into(),
    }
}

fn flags(f: &Fixture) -> Vec<OneWayFlag> {
    let (_, flags) = orch_store::v4::last_one_way(&f.conn, CARD)
        .unwrap()
        .unwrap();
    serde_json::from_value(flags.unwrap()).unwrap()
}

fn main_has_it(f: &Fixture) -> bool {
    f.git.tree_of(MAIN).unwrap() == f.changed
}

const REVIEW: &str = "one_way_review:C00001";

#[test]
fn a_judged_change_of_a_schema_waits_for_one_key_and_then_merges() {
    let (mut f, board) = schema_card(2);
    settle(&mut f);
    assert_eq!(f.state(CARD), "queued");
    assert!(!main_has_it(&f));
    let seen = shown(&f, &board);
    assert_eq!(seen.cards[0].one_way, [OneWayKind::DbMigration]);
    let raise = seen.cards[0].size_raised.as_ref().unwrap();
    assert_eq!(raise.to, orch_contract::CardSize::Standard);
    assert_eq!(raise.reasons[0].key, MessageKey::SizeSensitive);
    let item = row(&seen, TodoKind::OneWayReview).unwrap();
    assert_eq!(item.item_id, REVIEW);
    assert_eq!(item.one_way[0].paths, ["due.sql"]);
    assert_eq!(item.one_way[0].approval, None);
    let keys: Vec<_> = item
        .actions
        .iter()
        .map(|a| (a.key.as_str(), a.needs_confirm))
        .collect();
    assert_eq!(keys, [("enter", false), ("x", false), ("d", false)]);
    // The card says itself what it waits for.
    let told = uxview::explained(&f.conn, &facts(), Fixed.now(), &mut Default::default()).unwrap();
    let line = told.cards[0].activity.as_ref().unwrap();
    assert_eq!(line.stage.as_ref().unwrap().key, MessageKey::OneWayWaiting);

    let done = press(&mut f, &board, "a", REVIEW, approve());
    assert_eq!(done.status, ActionStatus::Done);
    assert!(row(&shown(&f, &board), TodoKind::OneWayReview).is_none());
    // The row is gone, so a second key is about nothing.
    let again = press(&mut f, &board, "b", REVIEW, approve());
    assert_eq!(again.status, ActionStatus::Stale);
    settle(&mut f);
    assert_eq!(f.state(CARD), "merged");
    assert!(main_has_it(&f));
    let approval = flags(&f)[0].approval.clone().unwrap();
    assert_eq!((approval.by.as_str(), approval.at), ("human", Fixed.now()));
}

#[test]
fn a_change_put_aside_is_no_failure_and_merges_once_the_person_confirms() {
    let (mut f, board) = schema_card(2);
    settle(&mut f);
    let asked = row(&shown(&f, &board), TodoKind::OneWayReview).unwrap();
    let asked = asked.one_way;
    let hold = ActionParams::OneWayHold {
        card_id: CARD.into(),
    };
    assert_eq!(
        press(&mut f, &board, "x", REVIEW, hold).status,
        ActionStatus::Done
    );
    settle(&mut f);
    let seen = shown(&f, &board);
    let held = seen.cards[0].hold.as_ref().unwrap();
    assert_eq!((held.hold_kind, held.strikes), (HoldKind::OneWay, 0));
    assert!(row(&seen, TodoKind::OneWayReview).is_none());
    let item = row(&seen, TodoKind::Unhold).unwrap();
    assert_eq!(item.title.key, MessageKey::TodoUnholdOneWayTitle);
    // Why, where and the way back stay on the row.
    assert_eq!(item.one_way, asked);
    assert!(item.actions[0].needs_confirm && !item.actions[0].human_only);
    // Auto takes nothing out of a hold.
    mode(&f, ApprovalMode::Auto);
    settle(&mut f);
    assert_eq!(f.state(CARD), "held");

    let asked = press(&mut f, &board, "r", &item.item_id, approve());
    assert_eq!(asked.status, ActionStatus::NeedsConfirm);
    let challenge = asked.challenge.unwrap();
    assert_eq!(challenge.op_label.key, MessageKey::ActionOneWayApproveLabel);
    assert_eq!(f.state(CARD), "held");
    let confirm = ActionParams::Confirm {
        challenge_id: challenge.challenge_id,
    };
    assert_eq!(
        press(&mut f, &board, "c", "", confirm).status,
        ActionStatus::Done
    );
    settle(&mut f);
    assert!(main_has_it(&f));
    assert!(flags(&f)[0].approval.is_some());
}

/// A card whose change the person put aside.
fn put_aside() -> (Fixture, Board) {
    let (mut f, board) = schema_card(2);
    settle(&mut f);
    shown(&f, &board);
    let hold = ActionParams::OneWayHold {
        card_id: CARD.into(),
    };
    press(&mut f, &board, "x", REVIEW, hold);
    let seen = shown(&f, &board);
    let item = row(&seen, TodoKind::Unhold).unwrap();
    let diagnosis = &item.actions[1];
    let opens = (diagnosis.key.as_str(), diagnosis.query.as_deref());
    assert_eq!(opens, ("d", Some("diagnosis")));
    (f, board)
}

/// Give an answer of the diagnosis and confirm it.
fn answer(f: &mut Fixture, board: &Board, params: ActionParams) {
    let asked = press(f, board, "h", HELD, params);
    assert_eq!(asked.status, ActionStatus::NeedsConfirm);
    let confirm = ActionParams::Confirm {
        challenge_id: asked.challenge.unwrap().challenge_id,
    };
    let done = press(f, board, "hc", "", confirm);
    assert_eq!(done.status, ActionStatus::Done);
}

const HELD: &str = "unhold:C00001";

#[test]
fn a_change_put_aside_can_be_made_again_another_way() {
    let (mut f, board) = put_aside();
    let report = uxview::diagnosis::load_diagnosis(&f.conn, CARD, None, None, Vec::new());
    let (why, ..) = report.unwrap().unwrap().summary;
    assert_eq!(why.key, MessageKey::OneWayHeld);

    let hint = ActionParams::HoldRetryHint {
        card_id: CARD.into(),
        hint: "keep the schema as it is".into(),
    };
    answer(&mut f, &board, hint);
    f.changed = one_file(&f.git, "due.sql", b"-- the date goes into the notes\n");
    f.worker.results.push_back(f.success());
    f.checker.results = [CheckResult::Pass, CheckResult::Pass].into();
    f.judge.results.push_back(pass());
    settle(&mut f);
    // The new change is no change of a schema, so nobody is asked about it.
    assert_eq!(flags(&f), []);
    assert!(main_has_it(&f));
}

#[test]
fn a_confirmation_lets_in_no_change_made_after_it_was_asked() {
    let (mut f, board) = put_aside();
    let asked = press(&mut f, &board, "r", HELD, approve());
    assert_eq!(asked.status, ActionStatus::NeedsConfirm);

    // While the question is open, another screen has the change made again, and the new one
    // drops the table.
    let hint = ActionParams::HoldRetryHint {
        card_id: CARD.into(),
        hint: "start the table again".into(),
    };
    answer(&mut f, &board, hint);
    f.changed = one_file(&f.git, "due.sql", b"DROP TABLE notes;\n");
    f.worker.results.push_back(f.success());
    f.checker.results = [CheckResult::Pass, CheckResult::Pass].into();
    f.judge.results.push_back(pass());
    settle(&mut f);
    assert_eq!(f.state(CARD), "queued");

    let confirm = ActionParams::Confirm {
        challenge_id: asked.challenge.unwrap().challenge_id,
    };
    let late = press(&mut f, &board, "c", "", confirm);
    assert_eq!(late.status, ActionStatus::Stale);
    assert!(flags(&f).iter().all(|flag| flag.approval.is_none()));
    settle(&mut f);
    assert_eq!(f.state(CARD), "queued");
    assert!(!main_has_it(&f));
}

/// A card that passed its judge under a version without the classifier, and main as it was.
#[test]
fn a_change_that_nobody_looked_at_is_looked_at_before_it_merges() {
    for auto in [false, true] {
        let (mut f, board) = schema_card(2);
        settle(&mut f);
        f.conn
            .execute("UPDATE attempts SET one_way_json = NULL", [])
            .unwrap();
        if auto {
            mode(&f, ApprovalMode::Auto);
        }
        settle(&mut f);
        assert_eq!(flags(&f)[0].kind, OneWayKind::DbMigration);
        assert_eq!(main_has_it(&f), auto, "in Auto nobody is asked");
        if auto {
            continue;
        }
        assert_eq!(f.state(CARD), "queued");
        let item = row(&shown(&f, &board), TodoKind::OneWayReview).unwrap();
        assert_eq!(item.one_way[0].paths, ["due.sql"]);
        let done = press(&mut f, &board, "a", REVIEW, approve());
        assert_eq!(done.status, ActionStatus::Done);
        settle(&mut f);
        assert!(main_has_it(&f));
    }
}

/// The same when main got the change another way: what it was is still said.
#[test]
fn an_unseen_change_that_main_has_already_is_looked_at_too() {
    let (mut f, board) = schema_card(2);
    settle(&mut f);
    f.conn
        .execute("UPDATE attempts SET one_way_json = NULL", [])
        .unwrap();
    let same = f.changed.clone();
    let moved = f.next_commit(&same);
    f.git.set_ref(MAIN, &moved).unwrap();
    settle(&mut f);
    assert_eq!(f.state(CARD), "queued");
    let item = row(&shown(&f, &board), TodoKind::OneWayReview).unwrap();
    assert_eq!(item.one_way[0].kind, OneWayKind::DbMigration);
}

/// What the merge queue does when main moved: the same attempt, classified again.
fn reclassified(f: &Fixture, change: impl FnOnce(&mut serde_json::Value)) {
    let (attempt, flags) = orch_store::v4::last_one_way(&f.conn, CARD)
        .unwrap()
        .unwrap();
    let mut flags = flags.unwrap();
    change(&mut flags);
    let stored = "UPDATE attempts SET one_way_json = ?1 WHERE id = ?2";
    f.conn
        .execute(stored, [flags.to_string(), attempt])
        .unwrap();
}

#[test]
fn a_confirmation_lets_in_nothing_more_of_the_same_attempt() {
    let (mut f, board) = put_aside();
    let asked = press(&mut f, &board, "r", HELD, approve());
    assert_eq!(asked.status, ActionStatus::NeedsConfirm);
    reclassified(&f, |flags| {
        let mut more = flags[0].clone();
        more["kind"] = "destructive_data".into();
        flags.as_array_mut().unwrap().push(more);
    });
    let confirm = ActionParams::Confirm {
        challenge_id: asked.challenge.unwrap().challenge_id,
    };
    let late = press(&mut f, &board, "c", "", confirm);
    assert_eq!(late.status, ActionStatus::Stale);
    assert_eq!(f.state(CARD), "held");
    assert!(flags(&f).iter().all(|flag| flag.approval.is_none()));
}

#[test]
fn a_change_whose_flags_cannot_be_read_waits_and_can_only_be_put_aside() {
    let (mut f, board) = schema_card(2);
    settle(&mut f);
    reclassified(&f, |flags| flags[0]["of_a_later_version"] = 1.into());
    settle(&mut f);
    assert_eq!(f.state(CARD), "queued");
    assert!(!main_has_it(&f));
    let item = row(&shown(&f, &board), TodoKind::OneWayReview).unwrap();
    assert_eq!(item.one_way, []);
    let refused = press(&mut f, &board, "a", REVIEW, approve());
    assert_eq!(refused.status, ActionStatus::Stale);
    settle(&mut f);
    assert!(!main_has_it(&f));
    let hold = ActionParams::OneWayHold {
        card_id: CARD.into(),
    };
    let done = press(&mut f, &board, "x", REVIEW, hold);
    assert_eq!(done.status, ActionStatus::Done);
    assert_eq!(f.state(CARD), "held");
}

#[test]
fn a_card_whose_change_is_put_aside_can_be_skipped() {
    let (mut f, board) = put_aside();
    let skip = ActionParams::HoldSkipCard {
        card_id: CARD.into(),
    };
    answer(&mut f, &board, skip);
    settle(&mut f);
    assert_eq!(f.state(CARD), "cancelled");
    assert!(!main_has_it(&f));
}

#[test]
fn auto_merges_the_change_without_a_question_and_without_a_name() {
    let (mut f, board) = schema_card(2);
    mode(&f, ApprovalMode::Auto);
    settle(&mut f);
    assert!(main_has_it(&f));
    assert_eq!(flags(&f)[0].approval, None);
    assert!(row(&shown(&f, &board), TodoKind::OneWayReview).is_none());
}

#[test]
fn another_mode_moves_a_card_that_waits() {
    let (mut f, board) = schema_card(2);
    settle(&mut f);
    assert_eq!(f.state(CARD), "queued");
    mode(&f, ApprovalMode::Auto);
    assert!(row(&shown(&f, &board), TodoKind::OneWayReview).is_none());
    settle(&mut f);
    assert!(main_has_it(&f));
}

#[test]
fn an_approval_holds_for_the_same_change_on_a_moved_main_and_not_for_a_new_attempt() {
    let (mut f, board) = schema_card(3);
    settle(&mut f);
    shown(&f, &board);
    press(&mut f, &board, "a", REVIEW, approve());
    let other = one_file(&f.git, "other.txt", b"x\n");
    let moved = f.next_commit(&other);
    f.git.set_ref(MAIN, &moved).unwrap();
    // The check on the new main fails, and a second worker makes the change again.
    f.checker.results = [
        CheckResult::Fail("no".into()),
        CheckResult::Pass,
        CheckResult::Pass,
    ]
    .into();
    f.worker.results.push_back(WorkResult::Succeeded {
        tree: {
            let text = format!("{SQL}ALTER TABLE notes ADD COLUMN done INT;\n");
            let own = one_file(&f.git, "due.sql", text.as_bytes());
            let mut both = f.git.ls_tree(&own).unwrap();
            both.extend(f.git.ls_tree(&other).unwrap());
            f.git.write_tree(&both).unwrap()
        },
        served_model: None,
    });
    f.judge.results.push_back(pass());
    settle(&mut f);
    // The first try got as far as its check without a second question.
    assert_eq!(f.checker.rechecks.len(), 1);
    assert_eq!(f.state(CARD), "queued");
    assert_eq!(flags(&f)[0].approval, None);
    assert!(row(&shown(&f, &board), TodoKind::OneWayReview).is_some());
}

#[test]
fn the_briefings_name_every_such_change_and_who_let_it_in() {
    let (mut f, board) = schema_card(2);
    settle(&mut f);
    shown(&f, &board);
    press(&mut f, &board, "a", REVIEW, approve());
    settle(&mut f);
    let told = |b: Option<Briefing>| {
        let flags = b.unwrap().one_way;
        assert_eq!(flags.len(), 1);
        (flags[0].kind, flags[0].approval.clone().unwrap().by)
    };
    let human = (OneWayKind::DbMigration, "human".to_owned());
    let at = Fixed.now();
    let goal = briefing::generate_goal_done_briefing(&mut f.conn, None, "G1", 0.7, at).unwrap();
    assert_eq!(told(goal), human);
    let away = briefing::generate_away_briefing(&mut f.conn, at - 1.0, 0.7, at).unwrap();
    assert_eq!(told(away), human);
    // An undone change is on main no longer.
    let undone = "UPDATE cards SET state = 'held', hold_kind = 'human_undo'";
    f.conn.execute(undone, []).unwrap();
    let goal = briefing::generate_goal_done_briefing(&mut f.conn, None, "G1", 0.7, at).unwrap();
    assert_eq!(goal.unwrap().one_way, []);
}
