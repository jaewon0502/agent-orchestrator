//! The models a person chose for one goal or one card (DESIGN.md §25.2 `w`, §25.4, `U14`, `U21`)
//! and what the difficulty of a card changes in the order of its routes (§23.1, `U9`).
//!
//! A pick of the card goes before one of its goal, and that before a pin of the settings
//! ([`ControlConfig::selectable`]). Whoever starts work asks here through [`applied::routes_of`],
//! and so do the plan, the pages of a choice and the answer to it: what a person is shown is what
//! the scheduler does.

use std::collections::{BTreeMap, HashMap};

use orch_contract::{
    CardKind, CardState, Difficulty, GoalModelOverride, ModelInfo, ModelPreset, PlanPreview,
};
use orch_store::read;
use orch_store::{Connection, StoreError, v4, work};

use super::codec::card_from_row;
use super::judging::single;
use super::{applied, claim, stall};
use crate::model::{Card, CardSpec, kind_str};
use crate::phase0::session;
use crate::policy::control::{ControlConfig, JUDGED_ROLES};
use crate::router::{self, Diversity, Offering, lacks_cross_verifier, same_model};
use crate::sizing::Size;
use crate::uxview::diagnosis::model_info;

/// The role that no pick of a card names: who judges it is a choice for the goal.
const VERIFY: &str = "verify";

/// How hard a card is, by the size the plan gave it.
pub(crate) fn difficulty(size: Size) -> Difficulty {
    match size {
        Size::Trivial | Size::Small => Difficulty::Easy,
        Size::Standard => Difficulty::Medium,
        Size::Large => Difficulty::Hard,
    }
}

/// What a person chose for a goal, and for one card of it.
#[derive(Clone, Default, PartialEq)]
pub(crate) struct Chosen {
    goal: Option<GoalModelOverride>,
    card: Option<String>,
    /// How hard the card is; none for work that belongs to no card.
    difficulty: Option<Difficulty>,
}

impl Chosen {
    pub(crate) fn of_goal(conn: &Connection, goal: &str) -> Result<Self, StoreError> {
        let mut chosen = Self::default();
        if orch_store::user_version(conn)? >= 4
            && let Some(models) = v4::goal_models(conn, goal)?
        {
            chosen.goal =
                Some(serde_json::from_value(models).map_err(|_| {
                    StoreError::Invalid("the models chosen for a goal cannot be read")
                })?);
        }
        Ok(chosen)
    }

    pub(super) fn of_card(conn: &Connection, card: &Card) -> Result<Self, StoreError> {
        Ok(Self::of_goal(conn, &card.goal_id)?
            .for_card(claim::pinned(conn, card)?, card.spec.size_planned))
    }

    fn for_card(self, card: Option<String>, size: Size) -> Self {
        Self {
            card,
            difficulty: Some(difficulty(size)),
            ..self
        }
    }

    /// The one route a person picked for `role`.
    pub(crate) fn pick(&self, role: &str) -> Option<&str> {
        let card = self.card.as_ref().filter(|_| role != VERIFY);
        let goal = self.goal.as_ref();
        card.or_else(|| goal?.role_pins.get(role))
            .map(String::as_str)
    }

    /// The routes of `role` in the order they are tried. A pick leaves only itself, or none when
    /// its route left the settings: another model takes its place only on the person's word.
    pub(crate) fn routes(&self, config: &ControlConfig, role: &str) -> Vec<Offering> {
        let all = config.role(role);
        if let Some(pick) = self.pick(role) {
            return all.iter().filter(|o| o.id == pick).cloned().collect();
        }
        let on = |o: &&Offering| self.takes(&o.model_vendor);
        let mut routes: Vec<Offering> = config.selectable(role).filter(on).cloned().collect();
        if routes.is_empty() {
            // The settings pin a company that is off for this goal, which lets go of the pin.
            routes = all.iter().filter(on).cloned().collect();
        }
        self.arrange(config, role, &mut routes);
        routes
    }

    fn takes(&self, vendor: &str) -> bool {
        let goal = self.goal.as_ref();
        goal.is_none_or(|g| g.enabled_vendors.iter().any(|v| v == vendor))
    }

    /// Put the lighter or the stronger models first among the routes of one account and company.
    /// Which account goes first stays the order of the control file. Its list for chores names the
    /// light models and its list for planning the strong ones: there is no table of models.
    fn arrange(&self, config: &ControlConfig, role: &str, routes: &mut [Offering]) {
        let preset = self.goal.as_ref().map(|g| g.preset);
        let strong_first = match preset {
            Some(ModelPreset::Best) => true,
            _ if role == VERIFY => return,
            Some(ModelPreset::Fast | ModelPreset::SaveLimit) => false,
            _ if !config.policy.parser.enabled => return,
            _ => match self.difficulty {
                Some(Difficulty::Easy) => false,
                Some(Difficulty::Hard) => true,
                _ => return,
            },
        };
        let listed = |role: &str, o: &Offering| {
            let mut models = config.role(role).iter();
            i8::from(models.any(|m| same_model(&m.model, &o.model)))
        };
        let group = |o: &Offering| (o.limit_owner.clone(), o.model_vendor.clone());
        let mut first = HashMap::new();
        for (i, o) in routes.iter().enumerate() {
            first.entry(group(o)).or_insert(i);
        }
        routes.sort_by_key(|o| {
            let weight = listed("plan", o) - listed("chore", o);
            (
                first[&group(o)],
                if strong_first { -weight } else { weight },
            )
        });
    }

    /// The routes of `role` that nobody took away. A limit or a missing login ends by itself.
    fn left(
        &self,
        conn: &Connection,
        config: &ControlConfig,
        role: &str,
    ) -> Result<Vec<Offering>, StoreError> {
        single::left(conn, &self.routes(config, role), &read::active_stops(conn)?)
    }

    /// `models` as this goal can have them: without a pin on a company that is off for it, and
    /// with what follows from the choice, whatever the request says of that.
    pub(crate) fn settled(config: &ControlConfig, mut models: GoalModelOverride) -> Self {
        let on = |vendor: &str| models.enabled_vendors.iter().any(|v| v == vendor);
        let off = |role: &str, id: &str| {
            let mut routes = config.role(role).iter();
            routes.any(|o| o.id == id && !on(&o.model_vendor))
        };
        let pinned = |pins: &BTreeMap<String, String>| -> Vec<String> {
            let gone = pins.iter().filter(|(role, id)| off(role, id));
            gone.map(|(role, _)| role.clone()).collect()
        };
        let mut adjusted = pinned(&models.role_pins);
        let let_go = pinned(&config.policy.parser.pins);
        adjusted.extend(
            let_go
                .into_iter()
                .filter(|r| !models.role_pins.contains_key(r)),
        );
        adjusted.sort();
        models.role_pins.retain(|role, _| !adjusted.contains(role));
        models.auto_adjusted = adjusted;
        let mut chosen = Self {
            goal: Some(models),
            ..Self::default()
        };
        let same_company = chosen.same_company(config);
        if let Some(models) = &mut chosen.goal {
            models.downgraded_same_vendor = same_company;
        }
        chosen
    }

    /// Whether the first build route has a judge of its own company at best.
    fn same_company(&self, config: &ControlConfig) -> bool {
        let verifiers = self.routes(config, VERIFY);
        let workers = self.routes(config, "build");
        workers.first().is_some_and(|w| {
            let judge = router::select_verify(&verifiers, &[(&w.model_vendor, &w.model)]);
            judge.is_some_and(|(_, rank)| rank == Diversity::SameVendorDiffModel)
        })
    }

    pub(crate) fn models(&self) -> Option<&GoalModelOverride> {
        self.goal.as_ref()
    }
}

/// A card that a model can be chosen for: one that is stored, or one of a plan that has not
/// started and is known there by its slug.
pub(crate) struct Subject {
    pub goal_id: String,
    pub role: &'static str,
    pub slug: Option<String>,
    /// Whether an attempt of it can still come.
    pub open: bool,
}

pub(crate) fn subject(conn: &Connection, card_id: &str) -> Result<Option<Subject>, StoreError> {
    if let Some(card) = read::get_card(conn, card_id)? {
        let role = [
            CardKind::Plan,
            CardKind::Test,
            CardKind::Build,
            CardKind::Chore,
        ]
        .map(kind_str)
        .into_iter()
        .find(|role| *role == card.kind);
        let goal = read::get_goal(conn, &card.goal_id)?;
        return Ok(role.map(|role| Subject {
            open: !matches!(card.state.as_str(), "merged" | "pinned" | "cancelled")
                && goal.is_some_and(|g| g.state == "active"),
            goal_id: card.goal_id,
            role,
            slug: None,
        }));
    }
    let sessions = session::list_active_sessions(conn, |_| None);
    let sessions = sessions.map_err(|_| StoreError::Invalid("a goal's screen cannot be read"))?;
    let planned = sessions.into_iter().find_map(|s| {
        let cards = s.plan?.cards.into_iter();
        let card = cards
            .into_iter()
            .find(|c| c.card_id.as_deref() == Some(card_id))?;
        Some(Subject {
            goal_id: s.goal_id,
            role: kind_str(card.kind),
            slug: Some(card.slug),
            open: true,
        })
    });
    Ok(planned)
}

/// The routes of the card's role. `false` for one that no other model could judge, where one can
/// now and the person has not let one model do both.
pub(crate) fn options(
    conn: &Connection,
    config: &ControlConfig,
    card: &Subject,
) -> Result<Vec<(Offering, bool)>, StoreError> {
    let goal = Chosen::of_goal(conn, &card.goal_id)?;
    let judges = judges_of(conn, config, &goal, &card.goal_id, card.role)?;
    let judged = |o: &Offering| {
        let judges = judges.as_ref();
        judges.is_none_or(|judges| !lacks_cross_verifier(o, judges))
    };
    let routes = config.role(card.role).iter();
    Ok(routes.map(|o| (o.clone(), judged(o))).collect())
}

/// The judges that the work of `role` for `goal` can have with the models `chosen`, where they
/// decide which route may take it (§8.4). `None` where no route has a judge of another model
/// anyway, and where the person let one model write and judge the goal.
pub(crate) fn judges_of(
    conn: &Connection,
    config: &ControlConfig,
    chosen: &Chosen,
    goal: &str,
    role: &str,
) -> Result<Option<Vec<Offering>>, StoreError> {
    if !JUDGED_ROLES.contains(&role) || single::accepted(conn, goal)? {
        return Ok(None);
    }
    let judges = chosen.left(conn, config, VERIFY)?;
    let mut workers = chosen.left(conn, config, role)?.into_iter();
    let judged = workers.any(|w| !lacks_cross_verifier(&w, &judges));
    Ok(judged.then_some(judges))
}

/// Whether `next` would leave work of `goal` without a judge of another model, a card that a
/// person picked a model for included, where the models it has now do not.
pub(crate) fn leaves_no_judge(
    conn: &Connection,
    config: &ControlConfig,
    goal: &str,
    next: &Chosen,
) -> Result<bool, StoreError> {
    let now = Chosen::of_goal(conn, goal)?;
    let judges = next.left(conn, config, VERIFY)?;
    let picks = picks_of(conn, goal)?;
    for role in JUDGED_ROLES {
        let Some(before) = judges_of(conn, config, &now, goal, role)? else {
            continue;
        };
        let mut picked = config.role(role).iter();
        let picked = picked.any(|o| {
            let picks = picks.iter().any(|(kind, id)| kind == role && *id == o.id);
            picks && lacks_cross_verifier(o, &judges) && !lacks_cross_verifier(o, &before)
        });
        if picked || judges_of(conn, config, next, goal, role)?.is_none() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The role and the route of every pick for a card of `goal` that can still have an attempt.
fn picks_of(conn: &Connection, goal: &str) -> Result<Vec<(String, String)>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT kind, pinned_offering FROM cards WHERE goal_id = ?1 \
         AND pinned_offering IS NOT NULL AND state NOT IN ('merged', 'pinned', 'cancelled')",
    )?;
    let rows = stmt.query_map([goal], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let mut picks: Vec<(String, String)> = rows.collect::<Result<_, _>>()?;
    if let Some(row) = v4::get_phase0_session(conn, goal)? {
        let kinds = row.plan.as_ref().and_then(|p| p["cards"].as_array());
        for card in kinds.into_iter().flatten() {
            let pin = card["slug"].as_str().and_then(|slug| row.pins.get(slug));
            if let Some((kind, id)) = card["kind"].as_str().zip(pin) {
                picks.push((kind.to_owned(), id.clone()));
            }
        }
    }
    Ok(picks)
}

/// The cards that wait to start or to be judged where a person chose models, for them or for
/// their goal.
pub(crate) fn waiting(conn: &Connection) -> Result<Vec<Card>, StoreError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT c.id FROM cards c JOIN goals g ON g.id = c.goal_id \
         WHERE c.state IN ('waiting', 'ready', 'judging') \
         AND (c.pinned_offering IS NOT NULL OR g.model_override_json IS NOT NULL)",
    )?;
    let ids = stmt.query_map([], |r| r.get(0))?;
    let ids: Vec<String> = ids.collect::<Result<_, _>>()?;
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let rows = read::list_cards_by_id(conn, &ids)?;
    Ok(rows.iter().filter_map(|r| card_from_row(r).ok()).collect())
}

/// What the next step of a card needs.
pub(crate) struct Needs {
    /// The route a person picked for it, themselves or with the goal: its id, and the route while
    /// the settings still have it.
    pub picked: Option<(String, Option<Offering>)>,
    /// Who could judge a build, which starts only while one of them can.
    pub judges: Vec<Offering>,
}

pub(crate) fn needs(conn: &Connection, card: &Card) -> Result<Option<Needs>, StoreError> {
    let Some(config) = applied::control_of(conn) else {
        return Ok(None);
    };
    let chosen = Chosen::of_card(conn, card)?;
    let role = match card.state {
        CardState::Judging => VERIFY,
        _ => kind_str(card.spec.kind),
    };
    let picked = chosen.pick(role);
    let picked = picked.map(|id| (id.to_owned(), chosen.routes(&config, role).pop()));
    let mut judges = Vec::new();
    if role == kind_str(CardKind::Build) {
        judges = chosen.routes(&config, VERIFY);
        if let Some((_, Some(o))) = &picked {
            judges.retain(|judge| !same_model(&judge.model, &o.model));
        }
    }
    Ok(Some(Needs { picked, judges }))
}

/// Whether the share that is kept for the person holds `route` back from `card` now. A pick for
/// the card alone goes past it.
pub(crate) fn kept_back(
    conn: &Connection,
    card: &Card,
    route: Offering,
    now: f64,
) -> Result<bool, StoreError> {
    let Some(config) = applied::control_of(conn) else {
        return Ok(false);
    };
    if card.state == CardState::Judging || claim::pinned(conn, card)?.is_some() {
        return Ok(false);
    }
    let mut left = vec![route];
    let off = applied::unavailable(conn, now)?;
    let quota = &config.policy.quota;
    applied::keep_shares(conn, Some(&card.goal_id), &mut left, quota, &off, now)?;
    Ok(left.is_empty())
}

/// Say of every card of a plan that has not started which route its first attempt would take now
/// (§27.7 `PlanCard.route`). A route that a person picked is shown while it waits, too.
pub(crate) fn of_plan(
    conn: &Connection,
    goal_id: &str,
    plan: &mut PlanPreview,
    now: f64,
) -> Result<(), StoreError> {
    let goal = Chosen::of_goal(conn, goal_id)?;
    let pins = v4::get_phase0_session(conn, goal_id)?.map(|row| row.pins);
    let specs = session::load_plan_specs(conn, goal_id)?.unwrap_or_default();
    let stops = read::active_stops(conn)?;
    let off = applied::unavailable(conn, now)?;
    let nobody = work::CardRetry::default();
    let mut wrote: HashMap<String, String> = HashMap::new();
    // Tests first: another route than the one that writes them builds, if there is one.
    let mut order: Vec<_> = plan.cards.iter_mut().collect();
    order.sort_by_key(|c| c.kind != CardKind::Test);
    for shown in order {
        let spec = specs.iter().find(|s| s.slug == shown.slug).cloned();
        let mut spec = spec.unwrap_or_else(|| CardSpec::new(&shown.slug, shown.kind, "", ""));
        if shown.difficulty == Some(Difficulty::Medium) {
            // The card file has the size from before intake raised it.
            spec.size_planned = Size::Standard;
        }
        let pin = pins.as_ref().and_then(|pins| pins.get(&shown.slug));
        let chosen = goal.clone().for_card(pin.cloned(), spec.size_planned);
        let role = kind_str(shown.kind);
        let size = spec.size_planned;
        let build = spec.acceptance.as_ref();
        let author = build.filter(|_| shown.kind == CardKind::Build);
        let author = author.and_then(|a| wrote.get(&a.card)).cloned();
        let card = Card::new("", goal_id, "", "", spec, CardState::Ready);
        let Ok(mut config) = applied::routes_with(conn, role, &chosen) else {
            return Ok(());
        };
        single::keep_judged(conn, &card, &mut config)?;
        let picked = config.workers.first().cloned();
        let picked = picked.filter(|_| chosen.pick(role).is_some());
        if pin.is_none() {
            claim::choose_workers(conn, &card, &mut config, now)?;
        }
        let mut routes = Vec::new();
        for o in config.workers {
            let one = std::slice::from_ref(&o);
            let judged = stall::routed(conn, &card, one, &config.verifiers, &nobody, &stops, &off)?;
            if judged.possible() {
                routes.push(o);
            }
        }
        let next = router::next_step(routes, author.as_deref(), &nobody.avoid, size, 0);
        let next = next.or_else(|| picked.map(|o| (o.clone(), o.effort)));
        shown.route = next.as_ref().map(|(o, _)| o.id.clone());
        if let Some((o, _)) = next.as_ref().filter(|_| shown.kind == CardKind::Test) {
            wrote.insert(shown.slug.clone(), o.id.clone());
        }
        shown.model = next.map(|(o, effort)| ModelInfo {
            effort,
            ..model_info(&o, None)
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::control::parse_control;

    /// Claude Code has a strong and a light model for building, and Codex one beside them. The
    /// settings pin the judge.
    fn config(policy: &str) -> ControlConfig {
        let one = |harness: &str, route: &str, model: &str| {
            format!(
                "{{ harness = '{harness}', route = '{route}', model = '{model}', effort = 'high' }}"
            )
        };
        let (strong, light, codex, agy) = (
            one("claude", "claude_plan", "strong"),
            one("claude", "claude_plan", "light"),
            one("codex", "codex_chatgpt", "writer"),
            one("agy", "google_plan", "other"),
        );
        let routes = [
            ("plan", vec![&strong, &codex]),
            ("test", vec![&agy, &light]),
            ("build", vec![&codex, &strong, &light]),
            ("verify", vec![&light, &strong, &agy]),
            ("chore", vec![&light]),
        ]
        .map(|(role, list)| {
            let list: Vec<&str> = list.into_iter().map(String::as_str).collect();
            format!("[roles.{role}]\nofferings = [{}]\n", list.join(", "))
        });
        let aliases = "[harness.claude]\n\
            strong = { model = 'big', vendor = 'anthropic' }\n\
            light = { model = 'small', vendor = 'anthropic' }\n\
            [harness.codex]\nwriter = { model = 'code', vendor = 'openai' }\n\
            [harness.agy]\nother = { model = 'pro', vendor = 'google' }\n";
        let files = [
            ("routes.toml", routes.concat()),
            ("aliases.toml", aliases.to_owned()),
            ("hosts.toml", "[hosts.mac]\nkind = 'mac'\n".to_owned()),
            ("policy.toml", policy.to_owned()),
            ("rubrics/default.md", "x\n".to_owned()),
        ];
        let files = files.map(|(name, text)| (name.to_owned(), text));
        parse_control(&BTreeMap::from(files)).unwrap()
    }

    fn models(preset: ModelPreset, vendors: &[&str], pins: &[(&str, &str)]) -> GoalModelOverride {
        GoalModelOverride {
            preset,
            enabled_vendors: vendors.iter().map(|v| (*v).to_owned()).collect(),
            allow_api: false,
            allow_free_tier: false,
            role_pins: pins
                .iter()
                .map(|(role, id)| ((*role).to_owned(), (*id).to_owned()))
                .collect(),
            auto_adjusted: Vec::new(),
            downgraded_same_vendor: false,
        }
    }

    fn names(chosen: &Chosen, config: &ControlConfig, role: &str) -> Vec<String> {
        let routes = chosen.routes(config, role).into_iter();
        routes.map(|o| o.model_alias).collect()
    }

    const ALL: [&str; 3] = ["anthropic", "google", "openai"];
    const STRONG: &str = "claude.claude_plan.strong.high";
    const LIGHT: &str = "claude.claude_plan.light.high";

    /// `U9`: within one account; which account goes first is the control file's word.
    #[test]
    fn an_easy_card_tries_the_light_model_of_an_account_first_and_a_hard_one_the_strong() {
        let config = config("");
        let of = |size| names(&Chosen::default().for_card(None, size), &config, "build");
        assert_eq!(of(Size::Small), ["writer", "light", "strong"]);
        assert_eq!(of(Size::Standard), ["writer", "strong", "light"]);
        assert_eq!(of(Size::Large), ["writer", "strong", "light"]);
        // Not where the person turned that off.
        let off = super::tests::config("[parser]\nenabled = false\n");
        let easy = Chosen::default().for_card(None, Size::Small);
        assert_eq!(names(&easy, &off, "build"), ["writer", "strong", "light"]);
    }

    #[test]
    fn a_preset_of_the_goal_counts_for_every_card_of_it() {
        let config = config("[parser]\nenabled = false\n");
        let of = |preset, role| {
            let chosen = Chosen::settled(&config, models(preset, &ALL, &[]));
            names(&chosen.for_card(None, Size::Standard), &config, role)
        };
        for preset in [ModelPreset::Fast, ModelPreset::SaveLimit] {
            assert_eq!(of(preset, "build"), ["writer", "light", "strong"]);
            assert_eq!(of(preset, "verify"), ["light", "strong", "other"]);
        }
        assert_eq!(
            of(ModelPreset::Best, "build"),
            ["writer", "strong", "light"]
        );
        assert_eq!(
            of(ModelPreset::Best, "verify"),
            ["strong", "light", "other"]
        );
    }

    #[test]
    fn a_pick_of_the_card_goes_before_the_goals_and_that_before_a_pin_of_the_settings() {
        let pins = format!(
            "[parser.pins]\nbuild = 'codex.codex_chatgpt.writer.high'\nverify = '{LIGHT}'\n"
        );
        let config = config(&pins);
        let build = |chosen: &Chosen| names(chosen, &config, "build");
        assert_eq!(build(&Chosen::default()), ["writer"]);
        let goal = models(ModelPreset::Balanced, &ALL, &[("build", STRONG)]);
        let goal = Chosen::settled(&config, goal);
        assert_eq!(build(&goal), ["strong"]);
        let card = goal.for_card(Some(LIGHT.to_owned()), Size::Standard);
        assert_eq!(build(&card), ["light"]);
        // Who judges is no choice of a card.
        assert_eq!(names(&card, &config, "verify"), ["light"]);
        // A route that left the settings is not swapped for another.
        let gone = Chosen::default().for_card(Some("gone".to_owned()), Size::Standard);
        assert!(build(&gone).is_empty());
    }

    #[test]
    fn a_company_that_is_off_for_the_goal_lets_go_of_the_pins_on_it() {
        let config = config(&format!("[parser.pins]\nverify = '{LIGHT}'\n"));
        let asked = models(
            ModelPreset::Balanced,
            &["openai", "google"],
            &[("build", STRONG)],
        );
        let chosen = Chosen::settled(&config, asked);
        assert_eq!(names(&chosen, &config, "build"), ["writer"]);
        assert_eq!(names(&chosen, &config, "verify"), ["other"]);
        let kept = chosen.models().unwrap();
        assert_eq!(kept.auto_adjusted, ["build", "verify"]);
        assert!(kept.role_pins.is_empty() && !kept.downgraded_same_vendor);
        let asked = models(ModelPreset::Balanced, &["anthropic"], &[]);
        assert!(
            Chosen::settled(&config, asked)
                .models()
                .unwrap()
                .downgraded_same_vendor
        );
    }
}
