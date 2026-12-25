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
    room.db.execute_batch(
        "INSERT INTO limit_state (limit_owner, window_name, exhausted_until, updated_at) \
         VALUES ('anthropic:subscription', '', 5000.0, 1.0)",
    )?;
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
