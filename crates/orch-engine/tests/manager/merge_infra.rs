use super::*;

#[test]
fn aborted_intent_backs_off_before_holding_the_card_without_a_strike() {
    let mut f = Fixture::new(false);
    let clock = Manual(std::cell::Cell::new(0.0));
    f.worker.results.push_back(f.success());
    f.judge.results.push_back(pass());
    f.checker.results = (0..6).map(|_| CheckResult::Pass).collect();
    assert!(f.timed(&clock).tick().unwrap());
    f.conn
        .execute_batch(
            "CREATE TEMP TRIGGER reject_intent BEFORE UPDATE ON merges
             WHEN NEW.status = 'committing' BEGIN SELECT RAISE(ABORT, 'aborted intent'); END;",
        )
        .unwrap();
    for now in [0., 30., 90., 210., 450.] {
        clock.0.set(now);
        let error = f.timed(&clock).tick().unwrap_err();
        assert!(error.to_string().contains("aborted intent"));
        assert!(!f.timed(&clock).tick().unwrap());
    }
    let hold = read::card_hold(&f.conn, CARD).unwrap().unwrap();
    assert_eq!(hold.kind.as_deref(), Some("infra"));
    assert_eq!(
        work::get_merge(&f.conn, "M1").unwrap().unwrap().status,
        "failed"
    );
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    assert_eq!(f.git.tree_of(MAIN).unwrap(), f.base);
    assert_eq!(f.checker.rechecks.len(), 5);
    assert_eq!(f.worker.steps.len(), 1);
}

#[test]
fn aborted_completion_leaves_the_intent_for_recovery_without_backoff() {
    let mut f = Fixture::new(false);
    f.worker.results.push_back(f.success());
    f.judge.results.push_back(pass());
    f.checker.results = [CheckResult::Pass, CheckResult::Pass].into();
    assert!(f.engine().tick().unwrap());
    f.conn
        .execute_batch(
            "CREATE TEMP TRIGGER reject_completion BEFORE UPDATE ON merges
             WHEN NEW.status = 'merged' BEGIN SELECT RAISE(ABORT, 'aborted completion'); END;",
        )
        .unwrap();
    let error = f.engine().tick().unwrap_err();
    assert!(error.to_string().contains("aborted completion"));
    let intent = work::get_merge(&f.conn, "M1").unwrap().unwrap();
    assert_eq!(intent.status, "committing");
    assert_eq!(intent.candidate_sha, f.git.ref_value(MAIN).unwrap());
    assert_eq!(f.state(CARD), "merging");
    assert!(work::get_card_retry(&f.conn, CARD).unwrap().is_none());
    f.conn
        .execute_batch("DROP TRIGGER reject_completion")
        .unwrap();
    assert!(f.engine().recover().unwrap());
    assert_eq!(f.state(CARD), "merged");
    assert_eq!(intent.candidate_sha, f.git.ref_value(MAIN).unwrap());
    assert_eq!(f.checker.rechecks.len(), 1);
}
