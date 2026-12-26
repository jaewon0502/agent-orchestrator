//! The models of a plan (§25.4 `Space`) and of a goal (§25.2 `w`) before the goal starts.

use orch_contract::{Difficulty, GoalModelOverride, ModelPreset, PlanCard};

use super::*;
use crate::uxview::{TodoVersions, explained};

const CRITIC: &str = "claude.claude_plan.critic.max";
const OTHER: &str = "agy.google_plan.other.none";
const WRITER: &str = "codex.codex_chatgpt.writer.high";

/// A goal whose plan waits for its launch, with two routes for builds and chores.
fn planned() -> Test<Room> {
    let script = Script::new(&[NO_QUESTIONS, &design("Notes"), &cards()]);
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    let critic = "{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' }";
    let one = format!("offerings = [{critic}]");
    let two = "{ harness = 'agy', route = 'google_plan', model = 'other' }";
    let two = format!("offerings = [{critic}, {two}]");
    let mut routes = apply::tests::ROUTES.to_owned();
    for role in ["build", "chore"] {
        let role = format!("[roles.{role}]\n");
        routes = routes.replace(&format!("{role}{one}"), &format!("{role}{two}"));
    }
    let folder = apply::tests::folder("[hosts.mac]\nkind = 'mac'\n", &routes);
    let plan = apply::plan(&room.db, folder.path())?;
    apply::apply(&mut room.db, folder.path(), &plan.hash, 2.0)?;
    run_until_settled(&room, &script);
    room.confirm();
    run_until_settled(&room, &script);
    assert_eq!(room.phase(), GoalPhase::Launching);
    Ok(room)
}

/// Other routes than those of [`planned`] for these roles, applied by the person.
fn reapply(room: &mut Room, roles: &[(&str, &[&str])]) -> Test {
    let mut routes = String::new();
    for (role, ids) in roles {
        let one = |id: &&str| {
            let parts: Vec<&str> = id.split('.').collect();
            let effort = match parts[3] {
                "none" => String::new(),
                effort => format!(", effort = '{effort}'"),
            };
            format!(
                "{{ harness = '{}', route = '{}', model = '{}'{effort} }}",
                parts[0], parts[1], parts[2]
            )
        };
        let ids: Vec<String> = ids.iter().map(one).collect();
        routes += &format!("[roles.{role}]\nofferings = [{}]\n", ids.join(", "));
    }
    let folder = apply::tests::folder("[hosts.mac]\nkind = 'mac'\n", &routes);
    let plan = apply::plan(&room.db, folder.path())?;
    apply::apply(&mut room.db, folder.path(), &plan.hash, 3.0)?;
    Ok(())
}

fn switch_off(room: &Room, route: &str) -> Test {
    room.db.execute(
        "UPDATE offerings SET disabled = 1, disabled_reason = 'by hand' WHERE id = ?1",
        [route],
    )?;
    Ok(())
}

/// The account of this company has nothing left for now.
fn use_up(room: &Room, vendor: &str) -> Test {
    room.db.execute(
        "INSERT INTO limit_state (limit_owner, window_name, exhausted_until, updated_at) \
         VALUES (?1 || ':subscription', '', 5000.0, 1.0)",
        [vendor],
    )?;
    Ok(())
}

/// The plan's card `slug` as screen 3 has it.
fn shown(room: &Room, slug: &str) -> Test<PlanCard> {
    let (facts, now) = (EngineFacts::new("run", 1.0), room.clock.now());
    let snap = explained(&room.db, &facts, now, &mut TodoVersions::new())?;
    let plan = snap.phase0.into_iter().find_map(|s| s.plan);
    let cards = plan.ok_or("no plan")?.cards;
    Ok(cards
        .into_iter()
        .find(|c| c.slug == slug)
        .ok_or("no card")?)
}

fn pick(room: &mut Room, slug: &str, route: &str) -> Test<ActionResponse> {
    let card_id = shown(room, slug)?.card_id.ok_or("a card without an id")?;
    let params = ActionParams::CardSetModel {
        card_id,
        offering_id: route.to_owned(),
    };
    let now = room.clock.now();
    Ok(answer(&Board::new(), &mut room.db, None, params, now))
}

fn choose(room: &mut Room, vendors: &[&str], pins: &[(&str, &str)]) -> ActionResponse {
    let owned = |s: &&str| (*s).to_owned();
    let params = ActionParams::GoalSetModels {
        goal_id: room.goal.clone(),
        r#override: GoalModelOverride {
            preset: ModelPreset::Balanced,
            enabled_vendors: vendors.iter().map(owned).collect(),
            allow_api: false,
            allow_free_tier: false,
            role_pins: pins.iter().map(|(r, o)| (owned(r), owned(o))).collect(),
            auto_adjusted: Vec::new(),
            downgraded_same_vendor: false,
        },
    };
    let now = room.clock.now();
    answer(&Board::new(), &mut room.db, None, params, now)
}

fn why(answer: &ActionResponse) -> Option<MessageKey> {
    answer.error.as_ref().map(|e| e.message.key)
}

const ALL: [&str; 3] = ["anthropic", "google", "openai"];

#[test]
fn a_plan_says_how_hard_each_card_is_and_which_route_it_takes() -> Test {
    let room = planned()?;
    let (test, build) = (shown(&room, "add-test")?, shown(&room, "add")?);
    assert_eq!(build.difficulty, Some(Difficulty::Easy));
    assert_eq!(
        (test.route.as_deref(), build.route.as_deref()),
        (Some(WRITER), Some(CRITIC))
    );
    assert_eq!(
        build.model.and_then(|m| m.requested).as_deref(),
        Some("critic-model")
    );
    // Its account is used up now. The other route could start, but nobody is left to judge it.
    use_up(&room, "anthropic")?;
    assert_eq!(shown(&room, "add")?.route, None);
    assert_eq!(shown(&room, "add-test")?.route.as_deref(), Some(WRITER));
    Ok(())
}

#[test]
fn a_model_picked_in_the_plan_goes_with_its_card() -> Test {
    let mut room = planned()?;
    let id = shown(&room, "add")?.card_id;
    assert_eq!(pick(&mut room, "add", OTHER)?.status, ActionStatus::Done);
    assert_eq!(shown(&room, "add")?.route.as_deref(), Some(OTHER));
    // Another plan with the card keeps both, and a route that the role has not is refused.
    let mine = card_spec::plan(&room.db, &room.goal)?.ok_or("no cards")?;
    let mine = mine.cards_json.replacen("Do it", "Do it well", 1);
    assert_eq!(replaced(&mut room, mine)?.status, ActionStatus::Done);
    let again = shown(&room, "add")?;
    assert_eq!((&again.card_id, again.route.as_deref()), (&id, Some(OTHER)));
    assert_eq!(
        pick(&mut room, "add", WRITER)?.status,
        ActionStatus::Rejected
    );

    let goal = room.goal.clone();
    let made = session::launch_goal(&mut room.db, &goal, LaunchMode::Now, 10.0)
        .map_err(|e| format!("{e:?}"))?;
    assert!(made.created_card_ids.contains(id.as_ref().ok_or("no id")?));
    let row: (String, String, String) = room.db.query_row(
        "SELECT id, pinned_offering, difficulty FROM cards WHERE slug = 'add'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    assert_eq!((Some(row.0), &*row.1, &*row.2), (id, OTHER, "easy"));
    // The plan is no pick of its own any more.
    let left: String =
        (room.db).query_row("SELECT pins_json FROM phase0_sessions", [], |r| r.get(0))?;
    assert_eq!(left, "{}");
    Ok(())
}

#[test]
fn a_pick_that_leaves_no_other_judge_is_refused_until_the_person_lets_one_model_do_both() -> Test {
    let mut room = planned()?;
    let none = Some(MessageKey::DisabledSingleJudge);
    let done = choose(&mut room, &ALL, &[("verify", CRITIC)]);
    assert_eq!(done.status, ActionStatus::Done);
    // The goal builds with the one that this judge can judge.
    assert_eq!(shown(&room, "add")?.route.as_deref(), Some(OTHER));
    assert_eq!(why(&pick(&mut room, "add", CRITIC)?), none);
    assert_eq!(
        why(&choose(
            &mut room,
            &ALL,
            &[("verify", CRITIC), ("build", CRITIC)]
        )),
        none
    );
    // The pick of one card counts for the choice of its goal.
    assert_eq!(choose(&mut room, &ALL, &[]).status, ActionStatus::Done);
    assert_eq!(pick(&mut room, "add", CRITIC)?.status, ActionStatus::Done);
    assert_eq!(why(&choose(&mut room, &ALL, &[("verify", CRITIC)])), none);
    assert_eq!(shown(&room, "add")?.route.as_deref(), Some(CRITIC));

    let goal = room.goal.clone();
    orch_store::write(&mut room.db, |tx| {
        v4::accept_single_judge(tx, &goal, "human", 5.0)
    })?;
    let done = choose(&mut room, &ALL, &[("verify", CRITIC)]);
    assert_eq!(done.status, ActionStatus::Done);
    Ok(())
}

/// The same for a held card that goes on with another model (§25.5).
#[test]
fn a_held_card_is_not_sent_to_a_model_that_nobody_else_could_judge() -> Test {
    let mut room = planned()?;
    let goal = room.goal.clone();
    session::launch_goal(&mut room.db, &goal, LaunchMode::Now, 10.0)
        .map_err(|e| format!("{e:?}"))?;
    let done = choose(&mut room, &ALL, &[("verify", CRITIC)]);
    assert_eq!(done.status, ActionStatus::Done);
    room.db.execute(
        "UPDATE cards SET state = 'held', hold_kind = 'strikes' WHERE slug = 'add'",
        [],
    )?;
    let card_id: String =
        (room.db).query_row("SELECT id FROM cards WHERE slug = 'add'", [], |r| r.get(0))?;
    for (route, want) in [
        (CRITIC, Some(MessageKey::DisabledSingleJudge)),
        (OTHER, None),
    ] {
        let params = ActionParams::HoldRetryRoute {
            card_id: card_id.clone(),
            offering_id: route.to_owned(),
        };
        let now = room.clock.now();
        let asked = answer(&Board::new(), &mut room.db, None, params, now);
        assert_eq!(why(&asked), want, "{asked:?}");
        assert_eq!(asked.status == ActionStatus::NeedsConfirm, want.is_none());
    }
    Ok(())
}

/// §8.4: a test card starts without asking for a judge, so the choice of one for its goal keeps
/// it off the routes that this judge may not judge.
#[test]
fn a_test_card_goes_to_a_route_that_the_judge_of_its_goal_can_judge() -> Test {
    let mut room = planned()?;
    let two: &[&str] = &[OTHER, CRITIC];
    let roles = ["test", "build", "verify", "chore"].map(|role| (role, two));
    reapply(
        &mut room,
        &[&[("plan", &[CRITIC][..])][..], &roles].concat(),
    )?;
    assert_eq!(shown(&room, "add-test")?.route.as_deref(), Some(OTHER));
    let done = choose(&mut room, &ALL, &[("verify", OTHER)]);
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    assert_eq!(shown(&room, "add-test")?.route.as_deref(), Some(CRITIC));
    // The page of the goal says why the other one is passed over.
    let goal = room.goal.clone();
    let config = apply::applied_config(&room.db).ok_or("no settings")?;
    let chosen = crate::manager::chosen::Chosen::of_goal(&room.db, &goal)?;
    let roles =
        crate::uxview::orchestration::of_goal(&room.db, &config, &goal, &chosen, false, 10.0)?;
    let tests = roles.iter().find(|r| r.role == "test").ok_or("no role")?;
    assert_eq!(tests.active, [CRITIC]);
    let why = (tests.skipped.iter()).map(|s| (&*s.offering_id, s.reason.key));
    assert_eq!(
        why.collect::<Vec<_>>(),
        [(OTHER, MessageKey::DisabledSingleJudge)]
    );
    // It waits for that one. What the other one made would only wait for a judge.
    let made = session::launch_goal(&mut room.db, &goal, LaunchMode::Now, 10.0)
        .map_err(|e| format!("{e:?}"))?;
    let workers = |room: &Room| -> Test<Vec<String>> {
        let mut cards = made.created_card_ids.iter();
        let card = cards.find_map(|id| {
            let row = read::get_card(&room.db, id).ok()??;
            let card = crate::manager::codec::card_from_row(&row).ok()?;
            (row.slug == "add-test").then_some(card)
        });
        let config = applied::routes_of(&room.db, &card.ok_or("no card")?)?;
        Ok(config.workers.into_iter().map(|o| o.id).collect())
    };
    use_up(&room, "anthropic")?;
    assert_eq!(workers(&room)?, [CRITIC]);
    // One that is off does not come back by itself: the card runs and its judgment waits.
    switch_off(&room, CRITIC)?;
    assert_eq!(workers(&room)?, [OTHER, CRITIC]);
    Ok(())
}

/// The last judge of another model is the last one that is on, whatever the settings list.
#[test]
fn a_judge_that_is_off_does_not_make_a_pick_possible() -> Test {
    for stopped in [false, true] {
        let mut room = planned()?;
        let build: &[&str] = &[CRITIC, OTHER];
        reapply(
            &mut room,
            &[
                ("plan", &[CRITIC]),
                ("test", &[CRITIC]),
                ("build", build),
                ("verify", &[OTHER, WRITER]),
                ("chore", &[CRITIC]),
            ],
        )?;
        let none = Some(MessageKey::DisabledSingleJudge);
        // It comes back when its limit resets.
        use_up(&room, "openai")?;
        assert_eq!(pick(&mut room, "add", OTHER)?.status, ActionStatus::Done);
        if stopped {
            orch_store::write(&mut room.db, |tx| {
                let vendor = orch_store::write::StopScope::Vendor;
                orch_store::write::add_stop(tx, vendor, Some("openai"), 5.0)
            })?;
        } else {
            switch_off(&room, WRITER)?;
        }
        assert_eq!(why(&pick(&mut room, "add", OTHER)?), none);
        assert_eq!(why(&choose(&mut room, &ALL, &[("build", OTHER)])), none);
        // The card lost its judge before this choice, which takes none away.
        let done = choose(&mut room, &ALL, &[("build", CRITIC)]);
        assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    }
    Ok(())
}

/// §27.5: the pins of a goal as the pick of a card.
#[test]
fn a_goal_is_not_pinned_to_a_route_that_cannot_work_now() -> Test {
    let mut room = planned()?;
    use_up(&room, "google")?;
    let refused = choose(&mut room, &ALL, &[("build", OTHER)]);
    assert_eq!(why(&refused), Some(MessageKey::RouteSkipLimitExhausted));
    switch_off(&room, OTHER)?;
    let refused = choose(&mut room, &ALL, &[("build", OTHER)]);
    assert_eq!(why(&refused), Some(MessageKey::RouteSkipTurnedOff));
    assert!(v4::goal_models(&room.db, &room.goal)?.is_none());
    Ok(())
}

/// §5: what a company refused is not sent there again, and the page says so.
#[test]
fn a_card_is_not_picked_for_a_company_that_refused_it() -> Test {
    let mut room = planned()?;
    let id = shown(&room, "add")?.card_id.ok_or("no id")?;
    let goal = room.goal.clone();
    session::launch_goal(&mut room.db, &goal, LaunchMode::Now, 10.0)
        .map_err(|e| format!("{e:?}"))?;
    orch_store::write(&mut room.db, |tx| {
        let retry = work::CardRetry {
            blocked_vendors: BTreeSet::from(["google".to_owned()]),
            ..work::CardRetry::default()
        };
        work::save_card_retry(tx, &id, &retry, 11.0)
    })?;
    let mut pick = |route: &str| {
        let params = ActionParams::CardSetModel {
            card_id: id.clone(),
            offering_id: route.to_owned(),
        };
        let now = room.clock.now();
        answer(&Board::new(), &mut room.db, None, params, now)
    };
    assert_eq!(why(&pick(OTHER)), Some(MessageKey::RouteOffContentRefused));
    assert_eq!(pick(CRITIC).status, ActionStatus::Done);
    Ok(())
}

/// A build starts only while somebody can judge it, and its line says when that is what it
/// waits for.
#[test]
fn a_build_whose_judge_is_out_of_limits_says_so_and_not_that_its_model_is() -> Test {
    for (picked, judge) in [(Some(CRITIC), None), (None, Some(OTHER))] {
        let mut room = planned()?;
        if let Some(route) = picked {
            assert_eq!(pick(&mut room, "add", route)?.status, ActionStatus::Done);
        }
        if let Some(route) = judge {
            let done = choose(&mut room, &ALL, &[("verify", route)]);
            assert_eq!(done.status, ActionStatus::Done, "{done:?}");
        }
        let goal = room.goal.clone();
        session::launch_goal(&mut room.db, &goal, LaunchMode::Now, 10.0)
            .map_err(|e| format!("{e:?}"))?;
        room.db.execute_batch(
            "UPDATE cards SET state = 'pinned' WHERE slug = 'add-test';
             UPDATE cards SET state = 'ready' WHERE slug = 'add'",
        )?;
        use_up(&room, "google")?;
        let (facts, now) = (EngineFacts::new("run", 1.0), room.clock.now());
        let snap = explained(&room.db, &facts, now, &mut TodoVersions::new())?;
        let card = snap
            .cards
            .into_iter()
            .find(|c| c.state == orch_contract::CardState::Ready);
        let card = card.ok_or("no ready card")?;
        let stall = card.stall.ok_or("no reason")?.reason;
        assert_eq!(stall, orch_contract::StallCode::NoRoute);
        assert_eq!(card.route.as_deref(), picked);
        let line = card.activity.ok_or("no line")?;
        assert_eq!(line.verb, orch_contract::ActivityVerb::Judging);
        let stage = line.stage.ok_or("no reason")?.key;
        assert_eq!(stage, MessageKey::RouteSkipLimitExhausted);
    }
    Ok(())
}

/// A planning call goes by the goal's choice, and so does what its failure switches off.
#[test]
fn a_planning_route_of_the_goal_alone_is_switched_off_when_its_model_is_gone() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    reapply(
        &mut room,
        &[
            ("plan", &[CRITIC, OTHER]),
            ("test", &[WRITER]),
            ("build", &[CRITIC]),
            ("verify", &[CRITIC, OTHER]),
            ("chore", &[CRITIC]),
        ],
    )?;
    let pins = format!("[parser.pins]\nplan = '{CRITIC}'\n");
    let files: String = (room.db).query_row(
        "SELECT files FROM policy_snapshots ORDER BY id DESC LIMIT 1",
        [],
        |r| r.get(0),
    )?;
    let files: std::collections::BTreeMap<String, String> = serde_json::from_str(&files)?;
    let folder = apply::tests::folder(&files["hosts.toml"], &files["routes.toml"]);
    fs::write(folder.path().join("policy.toml"), pins)?;
    let plan = apply::plan(&room.db, folder.path())?;
    apply::apply(&mut room.db, folder.path(), &plan.hash, 4.0)?;
    let done = choose(&mut room, &ALL, &[("plan", OTHER)]);
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    let script = Script::default();
    let gone = Err(WorkerFailure::ModelUnavailable);
    script.answers.lock().unwrap().push_back(gone);
    run_until_settled(&room, &script);
    assert_eq!(script.asked().len(), 1);
    let off = "SELECT id FROM offerings WHERE disabled = 1";
    assert_eq!(apply::tests::rows(&room.db, off), [OTHER]);
    Ok(())
}

#[test]
fn a_goal_without_a_company_plans_with_the_others_and_says_what_it_cannot_have() -> Test {
    let mut room = planned()?;
    // Only this company plans here.
    let done = choose(&mut room, &["google", "openai"], &[]);
    assert_eq!(why(&done), Some(MessageKey::RouteSkipTurnedOff));
    assert!(v4::goal_models(&room.db, &room.goal)?.is_none());
    let unknown = choose(&mut room, &["anthropic", "nobody"], &[]);
    assert_eq!(unknown.status, ActionStatus::Rejected);
    Ok(())
}
