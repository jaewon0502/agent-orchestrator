//! A package of the machine (§25.5), from the person's `y` through the manager's own steps. brew is
//! a program of this test.

use orch_contract::{
    ActionParams, ActionRequest, ActionStatus, Expect, PackageChange, TodoItem, TodoKind,
};
use orch_store::work::NewAttempt;

use super::slow_checks::{serve, shown};
use super::*;
use crate::manager::codec::card_from_row;
use crate::manager::packages;
use crate::manager::system::tests::{Fake, asked};

/// The row that asks, as the screens have it.
fn row(resident: &Resident<'_, Seats>) -> Test<Option<TodoItem>> {
    let rows = shown(resident)?.todo.decide_now;
    let mut rows = rows.into_iter();
    Ok(rows.find(|i| i.kind == TodoKind::PackageRequest))
}

fn step_until(
    resident: &mut Resident<'_, Seats>,
    done: impl Fn(&Resident<'_, Seats>, Option<Step>) -> Test<bool>,
) -> Test {
    let since = Instant::now();
    loop {
        let step = resident.step(&mut Nothing::default());
        // The step that lets the card go on starts its worker too, for which this machine may
        // have no pytest.
        if done(resident, step.as_ref().ok().copied())? {
            return Ok(());
        }
        step?;
        assert!(since.elapsed() < Duration::from_secs(30), "it never came");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_yes_installs_beside_the_managers_work_and_outlives_a_stop() -> Test {
    let fake = Fake::mac();
    fake.put("slow", "");
    let tmp = tempfile::tempdir()?;
    let (paths, mut db) = startable(tmp.path())?;
    let c = card_from_row(&read::get_card(&db, "C00002")?.ok_or("card")?)?;
    orch_store::write(&mut db, |tx| {
        tx.execute("UPDATE goals SET phase = 'running'", [])?;
        work::insert_attempt(
            tx,
            &NewAttempt {
                id: "A00001",
                card_id: "C00002",
                lineage_id: "L1",
                role: "R1",
                offering_id: "o",
                host_id: "local",
                base_sha: "b",
                start_tree: "t",
                started_at: 3.0,
                pgid: None,
            },
        )?;
        let ffmpeg = asked("ffmpeg", PackageChange::Add);
        assert!(packages::request(tx, &c, "A00001", &ffmpeg, 4.0)?);
        Ok(())
    })?;

    let clock = StepClock(Cell::new(100.0));
    let mut measure = roomy;
    let mut resident = resident_at(&paths, &clock, &mut measure)?;
    resident.packages.machine = fake.machine.clone();
    serve(&mut resident, Board::new())?;
    step_until(&mut resident, |r, _| Ok(row(r)?.is_some()))?;
    assert_eq!(fake.runs(""), 0, "nobody said yes");

    let asks = row(&resident)?.ok_or("no row")?;
    let params = ActionParams::PackageDecide {
        request_id: "D1".into(),
        decision: "approve".into(),
    };
    let req = ActionRequest {
        request_id: "r-1".into(),
        action: params.action(),
        item_id: Some(asks.item_id),
        target: asks.target,
        params,
        expect: Expect {
            snapshot_seq: None,
            item_version: Some(asks.version),
            blueprint: None,
            merge_id: None,
        },
    };
    let humans = resident.humans.as_ref().ok_or("no screens")?;
    let answer = humans
        .desk
        .board()
        .answer(&mut resident.conn, &humans.facts, &req, 0, 100.0)
        .map_err(|e| format!("{e:?}"))?;
    assert_eq!(answer.status, ActionStatus::Accepted);
    // The answer was to the row of the computer that runs this test, which may have no brew.
    orch_store::write(&mut resident.conn, |tx| {
        let command = fake.machine.plan(&asked("ffmpeg", PackageChange::Add)).argv;
        let key = "package_agreed:G1:add ffmpeg (system)";
        kv_set(tx, key, &serde_json::json!(command), 100.0)
    })?;
    // The manager goes on with its steps while brew works.
    step_until(&mut resident, |_, _| Ok(fake.runs("install") == 1))?;
    assert!(row(&resident)?.is_none());

    // `orch stop` ends the installation with everything else.
    fs::write(paths.stop_request(), "")?;
    step_until(&mut resident, |_, step| Ok(step == Some(Step::Stopped)))?;
    drop(resident);
    assert!(!fake.has("has"));

    // Once the person lets the work go on, the next manager has the answer from before.
    db.execute("UPDATE stops SET cleared_at = 101", [])?;
    fake.put("go", "");
    let mut resident = resident_at(&paths, &clock, &mut measure)?;
    resident.packages.machine = fake.machine.clone();
    step_until(&mut resident, |r, _| {
        Ok(read::kv_get(&r.conn, "package:D1")?.is_some())
    })?;
    assert!(fake.has("has"));
    assert_eq!(fake.runs("install"), 2);
    Ok(())
}
