//! Read the last applied worker and verifier routes. Never consult draft files
//! or promote an offering left over from an older policy.
//!
//! The snapshot is read as `orch policy apply` checked it, with the policy parser
//! ([`parse_control`], as the v4 reference's `Manager._load_config` does): a bundle it refuses
//! gives no routes.
//!
//! The resident and the screens read it many times a step, so each row is checked once: an
//! unchanged row is decoded, hashed and parsed only the first time it is read.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use orch_store::routes::Unavailable;
use orch_store::{Connection, StoreError};

use super::chosen::Chosen;
use super::engine::{Error, Result, stopped};
use super::judging::single;
use super::live;
use crate::admission::{GIB, Mode};
use crate::events;
use crate::model::{Card, kind_str};
use crate::policy::control::{ControlConfig, parse_control};
use crate::policy::hosts::{HostConfig, HostKind};
use crate::policy::schema::{MemoryMode, QuotaPolicy};
use crate::policy::snapshot::{Files, bundle_hash};
use crate::quota;
use crate::router::Offering;

/// What a place inside this Mac takes when hosts.toml does not say.
const VM_DEFAULT_GIB: f64 = 2.0;

const WORKER_ROLES: [&str; 4] = ["plan", "test", "build", "chore"];

fn active_offerings(conn: &Connection) -> Option<BTreeMap<String, Offering>> {
    let mut query = conn
        .prepare(
            "SELECT id, harness, route, model_alias, model, effort, model_vendor, limit_owner
             FROM offerings WHERE in_config = 1",
        )
        .ok()?;
    let rows = query
        .query_map([], |r| {
            Ok(Offering {
                id: r.get(0)?,
                harness: r.get(1)?,
                route: r.get(2)?,
                model_alias: r.get(3)?,
                model: r.get(4)?,
                effort: r.get(5)?,
                model_vendor: r.get(6)?,
                limit_owner: r.get(7)?,
            })
        })
        .ok()?;
    rows.map(|row| row.ok().map(|o| (o.id.clone(), o)))
        .collect()
}

pub(super) struct Config {
    /// The models a person chose, which the routes follow.
    pub chosen: Chosen,
    pub workers: Vec<Offering>,
    pub verifiers: Vec<Offering>,
    pub all: Vec<Offering>,
    pub mode: Mode,
    /// `[memory] max_workers`: the person's number, `None` for `"auto"` (§7.4).
    pub max_workers: Option<u32>,
    /// `hosts.toml` `[hosts.mac] enabled`: whether this Mac takes new workers.
    pub mac_enabled: bool,
    /// Bytes that the places inside this Mac may take together (§17.4).
    pub vm_size: i64,
    pub quota: QuotaPolicy,
    pub snapshot: Snapshot,
}

#[derive(PartialEq)]
pub(super) struct Snapshot {
    pub hash: String,
    pub files: Arc<Files>,
    pub applied_at: f64,
}

/// A `policy_snapshots` row checked once, by its stored text and hash.
struct Checked {
    hash: String,
    raw: String,
    /// The decoded files when they match `hash`; `None` for a row that is refused.
    files: Option<Arc<Files>>,
    /// What [`parse_control`] makes of `files`, worked out when first asked for.
    control: OnceLock<Option<Arc<ControlConfig>>>,
}

#[cfg(test)]
thread_local! {
    /// Bundles parsed on this thread, which the tests count.
    static PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Checked {
    fn snapshot(&self, applied_at: f64) -> Option<Snapshot> {
        Some(Snapshot {
            hash: self.hash.clone(),
            files: Arc::clone(self.files.as_ref()?),
            applied_at,
        })
    }

    fn control(&self) -> Option<Arc<ControlConfig>> {
        self.control
            .get_or_init(|| {
                let files = self.files.as_ref()?;
                #[cfg(test)]
                PARSES.with(|n| n.set(n.get() + 1));
                parse_control(files).ok().map(Arc::new)
            })
            .clone()
    }
}

/// The rows checked last, newest first. A row is found again only when its stored text and
/// hash are both the same to the byte, so any change is checked anew, whichever database
/// it comes from.
struct Recent(Mutex<VecDeque<Arc<Checked>>>);

/// The policy in force and those applied just before it.
const KEPT: usize = 4;

static RECENT: Recent = Recent::new();

impl Recent {
    const fn new() -> Self {
        Self(Mutex::new(VecDeque::new()))
    }

    /// The newest row, and its `applied_at`, which is read anew every time.
    fn latest(&self, conn: &Connection) -> Option<(Arc<Checked>, f64)> {
        let (hash, raw, applied_at): (String, String, f64) = conn
            .query_row(
                "SELECT hash, files, applied_at FROM policy_snapshots ORDER BY id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .ok()?;
        Some((self.check(hash, raw), applied_at))
    }

    fn check(&self, hash: String, raw: String) -> Arc<Checked> {
        let mut rows = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(seen) = rows.iter().find(|c| c.hash == hash && c.raw == raw) {
            return Arc::clone(seen);
        }
        let files = serde_json::from_str::<Files>(&raw)
            .ok()
            .filter(|files| hash == bundle_hash(files))
            .map(Arc::new);
        let checked = Arc::new(Checked {
            hash,
            raw,
            files,
            control: OnceLock::new(),
        });
        rows.push_front(Arc::clone(&checked));
        rows.truncate(KEPT);
        checked
    }
}

// Reading an applied check policy does not depend on worker availability.
pub(super) fn snapshot_of(conn: &Connection) -> Option<Snapshot> {
    let (checked, applied_at) = RECENT.latest(conn)?;
    checked.snapshot(applied_at)
}

/// The parsed bundle of the snapshot [`snapshot_of`] reads; `None` when it gives none.
pub(super) fn control_of(conn: &Connection) -> Option<Arc<ControlConfig>> {
    RECENT.latest(conn)?.0.control()
}

fn applied(conn: &Connection, role: &str, chosen: &Chosen, recent: &Recent) -> Option<Config> {
    if !WORKER_ROLES.contains(&role) {
        return None;
    }
    let (checked, applied_at) = recent.latest(conn)?;
    let snapshot = checked.snapshot(applied_at)?;
    let config = checked.control()?;
    let configured = config.offerings();
    // The policy parser takes an alias as the reference does, a final line break too, but
    // an offering id holding one is no event subject: the failure handling of its run could
    // write no event, and its whole transaction would be undone. No route is given for it.
    if configured
        .iter()
        .any(|o| !events::subject_ok("offering", &o.id))
    {
        return None;
    }
    // One row per distinct offering, shared by all its roles. The engine
    // checks disabled flags, stops and quota before choosing a route.
    let active = active_offerings(conn)?;
    if configured.len() != active.len() || configured.iter().any(|o| active.get(&o.id) != Some(o)) {
        return None;
    }
    Some(Config {
        chosen: chosen.clone(),
        workers: chosen.routes(&config, role),
        verifiers: chosen.routes(&config, "verify"),
        all: active.into_values().collect(),
        mode: match config.policy.memory.mode {
            MemoryMode::Max => Mode::Max,
            MemoryMode::Normal => Mode::Normal,
        },
        max_workers: config.policy.memory.max_workers,
        mac_enabled: config
            .hosts
            .values()
            .all(|h| h.kind != HostKind::Mac || h.enabled),
        vm_size: vm_size(&config.hosts),
        quota: config.policy.quota.clone(),
        snapshot,
    })
}

/// The memory of the places in use that run inside this Mac; one without a
/// `memory_gib_hint` counts as [`VM_DEFAULT_GIB`].
fn vm_size(hosts: &BTreeMap<String, HostConfig>) -> i64 {
    let mac = |id: &str| hosts.get(id).is_some_and(|h| h.kind == HostKind::Mac);
    let gib: f64 = hosts
        .values()
        .filter(|h| {
            h.enabled && (h.kind == HostKind::DockerLocal || h.parent.as_deref().is_some_and(mac))
        })
        .map(|h| h.memory_gib_hint.unwrap_or(VM_DEFAULT_GIB))
        .sum();
    (gib * GIB as f64) as i64
}

/// The routes of `role` for nothing in particular: a person chose no models for it.
pub(super) fn routes(conn: &Connection, role: &str) -> Result<Config> {
    routes_with(conn, role, &Chosen::default())
}

pub(super) fn routes_with(conn: &Connection, role: &str, chosen: &Chosen) -> Result<Config> {
    let config = applied(conn, role, chosen, &RECENT);
    config.ok_or(Error::Invalid("applied worker routes unavailable"))
}

/// The routes of `card`, with the models a person chose for it and for its goal.
pub(super) fn routes_of(conn: &Connection, card: &Card) -> Result<Config> {
    let chosen = Chosen::of_card(conn, card)?;
    let mut config = routes_with(conn, kind_str(card.spec.kind), &chosen)?;
    single::keep_judged(conn, card, &mut config)?;
    Ok(config)
}

/// What may not take work now (§4.4). An account that can go on with bought credits past its
/// plan may, where the applied policy allows that (§12); it is then still in `credits`.
pub(crate) fn unavailable(
    conn: &Connection,
    now: f64,
) -> std::result::Result<Unavailable, StoreError> {
    let mut off = orch_store::routes::unavailable(conn, now)?;
    if !off.credits.is_empty()
        && !control_of(conn).is_some_and(|c| c.policy.credits.allow_claude_overage_fallback)
    {
        off.credits.clear();
    }
    Ok(off)
}

/// `None` while an applied route that is on has some of its limit left for new work. Else when
/// the first of them has again, if a CLI told that.
pub(crate) fn limits_reached(
    conn: &Connection,
    now: f64,
) -> std::result::Result<Option<Option<f64>>, StoreError> {
    let Ok(config) = routes(conn, "build") else {
        return Ok(None);
    };
    let stops = orch_store::read::active_stops(conn)?;
    let on = |o: &Offering, off: &Unavailable| {
        !off.disabled.contains(&o.id)
            && !stopped(&stops, "offering", &o.id)
            && !stopped(&stops, "vendor", &o.model_vendor)
    };
    let left = |at: f64| -> std::result::Result<Vec<Offering>, StoreError> {
        let off = unavailable(conn, at)?;
        let mut routes = config.all.clone();
        routes.retain(|o| {
            on(o, &off)
                && (off.credits.contains(&o.limit_owner) || !off.used_up(&o.limit_owner, &o.model))
        });
        keep_shares(conn, None, &mut routes, &config.quota, &off, at)?;
        Ok(routes)
    };
    let off = unavailable(conn, now)?;
    if !config.all.iter().any(|o| on(o, &off)) || !left(now)?.is_empty() {
        return Ok(None);
    }
    let mut resets = "SELECT exhausted_until AS at FROM limit_state WHERE at > ?1".to_owned();
    if orch_store::user_version(conn)? >= 4 {
        resets += " UNION SELECT resets_at AS at FROM quota_observations WHERE at > ?1";
    }
    let mut resets = conn.prepare(&format!("{resets} ORDER BY at"))?;
    let resets = resets.query_map([now], |r| r.get(0))?;
    for at in resets.collect::<std::result::Result<Vec<f64>, _>>()? {
        if !left(at)?.is_empty() {
            let known = !orch_store::routes::guessed(conn, at)?;
            return Ok(Some(known.then_some(at)));
        }
    }
    Ok(Some(None))
}

/// The CLIs of the applied routes that go on with bought credits past their plan (§12), and
/// since when.
pub(crate) fn on_credits(
    conn: &Connection,
    now: f64,
) -> std::result::Result<Vec<(String, f64)>, StoreError> {
    let off = unavailable(conn, now)?;
    let mut found = Vec::new();
    if off.credits.is_empty() {
        return Ok(found);
    }
    for o in active_offerings(conn).unwrap_or_default().into_values() {
        if off.on_credits(&o.limit_owner, &o.model)
            && let Some(since) = orch_store::routes::credits_since(conn, &o.limit_owner)?
        {
            found.push((o.harness, since));
        }
    }
    Ok(found)
}

/// Leave the workers whose account may take new work, by what was last seen of its limits
/// (§17.6): one that has reached the person's own share gets none, nor one with a tenth left,
/// so that judges and merges can go on. The rest come in the order in which the person wants
/// their limits spent (U17). An account on bought credits has no share left to keep. The share a
/// person set for `goal` alone (§25.2 `l`) goes before the one of the settings.
pub(super) fn keep_shares(
    conn: &Connection,
    goal: Option<&str>,
    workers: &mut Vec<Offering>,
    policy: &QuotaPolicy,
    off: &Unavailable,
    now: f64,
) -> std::result::Result<(), StoreError> {
    let accounts = live::accounts_of(workers);
    let own = goal.map(|g| share_of(conn, g)).transpose()?.flatten();
    let kept = own.unwrap_or(policy.human_reserve_pct);
    let kept = u8::try_from(kept).unwrap_or(100);
    let kept = kept.max(if policy.reserve_at_90pct { 10 } else { 0 });
    if kept > 0 {
        let rows = quota::derive_limit_rows(conn, &accounts, now)?;
        workers.retain(|o| {
            let mut own = rows.clone();
            own.retain(|r| r.window.as_deref().is_none_or(|w| live::limits_it(w, o)));
            off.on_credits(&o.limit_owner, &o.model)
                || quota::allows_auto_dispatch(&own, &o.limit_owner, kept)
        });
    }
    // With no order of the person's, the routes stay in the order they are listed in.
    if !policy.save_order.is_empty() {
        let accounts: Vec<_> = accounts.iter().collect();
        let order = quota::order_accounts_for_save(&accounts, &policy.save_order);
        workers.sort_by_key(|o| order.iter().position(|a| a.account == o.limit_owner));
    }
    Ok(())
}

/// The share the person chose on the design of `goal` that they confirmed last.
fn share_of(conn: &Connection, goal: &str) -> std::result::Result<Option<i64>, StoreError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(None);
    }
    // `SELECT (…)` gives one row, NULL when nothing is found.
    let sql = "SELECT (SELECT CASE json_extract(field_origins_json, \
               '$.\"contracts.work.limits.preset\"') WHEN 'human' \
               THEN json_extract(contracts_json, '$.work.limits.human_reserve_pct') END \
               FROM blueprints WHERE goal_id = ?1 AND confirmed_at IS NOT NULL \
               ORDER BY version DESC LIMIT 1)";
    Ok(conn.query_row(sql, [goal], |r| r.get(0))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn applied(conn: &Connection, role: &str, recent: &Recent) -> Option<Config> {
        super::applied(conn, role, &Chosen::default(), recent)
    }

    const CRITIC: &str =
        r#"{ harness = "claude", route = "claude_plan", model = "critic", effort = "max" }"#;
    const WRITER: &str =
        r#"{ harness = "codex", route = "codex_chatgpt", model = "writer", effort = "high" }"#;

    /// Every role: the Codex writer first for `test`, the critic for the rest.
    fn routes_toml() -> String {
        let mut text = format!(
            "[roles.test]\nofferings = [\n  {WRITER},\n  \
             {{ harness = \"agy\", route = \"google_plan\", model = \"other\" }},\n]\n\
             [roles.verify]\nofferings = [\n  \
             {{ harness = \"agy\", route = \"google_plan\", model = \"other\" }},\n  {CRITIC},\n]\n"
        );
        for role in ["plan", "build", "chore"] {
            text.push_str(&format!("[roles.{role}]\nofferings = [{CRITIC}]\n"));
        }
        text
    }
    const ALIASES: &str = r#"
        [harness.codex.writer]
        model = "test-model"
        vendor = "openai"
        [harness.agy.other]
        model = " other-model "
        vendor = "anthropic"
        [harness.claude.critic]
        model = "critic-model"
        vendor = "anthropic"
    "#;

    fn fixture() -> Connection {
        let mut db = Connection::open_in_memory().unwrap();
        orch_store::migrate(&mut db).unwrap();
        db.execute_batch(
            "INSERT INTO offerings
                (id, harness, route, model_alias, model, effort, model_vendor, limit_owner, disabled, updated_at)
             VALUES
                ('agy.google_plan.other.none','agy','google_plan','other','other-model',NULL,
                 'anthropic','google:subscription',0,1),
                ('claude.claude_plan.critic.max','claude','claude_plan','critic','critic-model','max',
                 'anthropic','anthropic:subscription',0,1),
                ('codex.codex_chatgpt.writer.high','codex','codex_chatgpt','writer','test-model','high',
                 'openai','openai:subscription',1,1);",
        ).unwrap();
        db
    }

    /// A whole bundle with `routes.toml`, `hosts.toml` and `policy.toml` as given.
    fn snapshot(db: &Connection, routes: &str, hosts: &str, policy: &str) {
        let files = Files::from([
            ("routes.toml".into(), routes.into()),
            ("aliases.toml".into(), ALIASES.into()),
            ("hosts.toml".into(), hosts.into()),
            ("policy.toml".into(), policy.into()),
            ("rubrics/default.md".into(), "x\n".into()),
        ]);
        db.execute(
            "INSERT INTO policy_snapshots(hash, files, applied_at) VALUES (?, ?, 1)",
            (bundle_hash(&files), serde_json::to_string(&files).unwrap()),
        )
        .unwrap();
    }

    #[test]
    fn the_places_in_use_inside_this_mac_take_memory_of_it() {
        let db = fixture();
        snapshot(
            &db,
            &routes_toml(),
            "[hosts.mac]
kind = 'mac'
[hosts.box]
kind = 'docker_local'
enabled = true
memory_gib_hint = 3.5
r2_image = 'checks:1'
[hosts.vm]
kind = 'docker_remote'
enabled = true
parent = 'mac'
ssh_target = 'orch@vm'
r2_image = 'checks:1'
[hosts.off]
kind = 'docker_local'
memory_gib_hint = 8
r2_image = 'checks:1'
[hosts.far]
kind = 'docker_remote'
enabled = true
memory_gib_hint = 16
ssh_target = 'orch@far'
r2_image = 'checks:1'
",
            "",
        );
        // 3.5 GiB as written, and 2 for the one that does not say.
        assert_eq!(routes(&db, "test").unwrap().vm_size, 11 * GIB / 2);
    }

    #[test]
    fn admission_uses_the_applied_memory_mode() {
        let db = fixture();
        for (mode, want) in [
            ("normal", Some(Mode::Normal)),
            ("max", Some(Mode::Max)),
            ("unrecognized", None),
        ] {
            snapshot(
                &db,
                &routes_toml(),
                "",
                &format!("[memory]\nmode = '{mode}'\n"),
            );
            assert_eq!(routes(&db, "test").ok().map(|c| c.mode), want, "{mode}");
        }
    }

    #[test]
    fn a_pinned_role_runs_the_pinned_model_only() {
        let db = fixture();
        let (agy, critic) = {
            snapshot(&db, &routes_toml(), "", "");
            let free = routes(&db, "test").unwrap();
            assert_eq!((free.workers.len(), free.verifiers.len()), (2, 2));
            (free.workers[1].clone(), free.verifiers[1].clone())
        };
        let pins = format!(
            "[parser.pins]\ntest = '{}'\nverify = '{}'\n",
            agy.id, critic.id
        );
        snapshot(&db, &routes_toml(), "", &pins);
        let pinned = routes(&db, "test").unwrap();
        assert_eq!(pinned.workers, [agy]);
        assert_eq!(pinned.verifiers, std::slice::from_ref(&critic));
        assert_eq!(routes(&db, "build").unwrap().workers, [critic]);
    }

    #[test]
    fn the_applied_number_of_workers_reaches_the_manager() {
        let db = fixture();
        for (text, want) in [("", None), ("'auto'", None), ("3", Some(3))] {
            let policy = match text {
                "" => String::new(),
                value => format!("[memory]\nmax_workers = {value}\n"),
            };
            snapshot(&db, &routes_toml(), "", &policy);
            assert_eq!(routes(&db, "test").unwrap().max_workers, want, "{text}");
        }
    }

    /// The person's order of routes is changed only for the order they want limits spent in.
    #[test]
    fn the_routes_stay_as_listed_without_a_save_order() {
        let db = fixture();
        let route = |id: &str, vendor: &str| Offering {
            id: id.into(),
            harness: "x".into(),
            route: "plan".into(),
            model_alias: id.into(),
            model: id.into(),
            effort: None,
            model_vendor: vendor.into(),
            limit_owner: format!("{vendor}:subscription"),
        };
        let listed = [
            route("a", "openai"),
            route("b", "google"),
            route("c", "openai"),
        ];
        let order = |save_order: &[&str]| {
            let policy = QuotaPolicy {
                save_order: save_order.iter().map(|v| (*v).to_owned()).collect(),
                ..QuotaPolicy::default()
            };
            let mut workers = listed.to_vec();
            keep_shares(
                &db,
                None,
                &mut workers,
                &policy,
                &Unavailable::default(),
                1.0,
            )
            .unwrap();
            workers.iter().map(|o| o.id.clone()).collect::<String>()
        };
        assert_eq!(order(&[]), "abc");
        assert_eq!(order(&["google"]), "bac");
        assert_eq!(order(&["openai"]), "acb");
    }

    #[test]
    fn bundle_matches_python_including_non_ascii_rubrics() {
        let files = Files::from([
            ("rubrics/example.md".into(), "café\n".into()),
            ("policy.toml".into(), "# \"ok\"\n".into()),
        ]);
        assert_eq!(
            bundle_hash(&files),
            "e3a29091756128827c2c1af624c1c6d6a25c413ff884897b08997a43065a9b5e"
        );
    }

    #[test]
    fn ordered_applied_roles_include_disabled_routes_for_the_scheduler() {
        let db = fixture();
        assert!(routes(&db, "test").is_err());
        snapshot(
            &db,
            &routes_toml(),
            "[hosts.mac]\nkind = \"mac\"\nenabled = true",
            "",
        );
        db.execute_batch("PRAGMA query_only = ON").unwrap();
        let Config {
            workers,
            verifiers,
            mode,
            vm_size,
            ..
        } = routes(&db, "test").unwrap();
        assert_eq!(vm_size, 0);
        assert_eq!(mode, Mode::Max);
        assert_eq!(workers[0].id, "codex.codex_chatgpt.writer.high");
        assert_eq!(workers[0].limit_owner, "openai:subscription");
        assert_eq!(workers[0].model, "test-model");
        assert_eq!(workers[1], verifiers[0]);
        assert_eq!(verifiers[1].model, "critic-model");
        assert_eq!(
            routes(&db, "build").unwrap().workers,
            [verifiers[1].clone()]
        );
        assert!(routes(&db, "verify").is_err());
    }

    #[test]
    fn latest_snapshot_must_be_intact_and_consistent_with_active_rows() {
        let db = fixture();
        snapshot(&db, &routes_toml(), "", "");
        assert!(routes(&db, "test").unwrap().mac_enabled);
        snapshot(
            &db,
            &routes_toml(),
            "[hosts.mac]\nkind = \"mac\"\nenabled = false",
            "",
        );
        assert!(!routes(&db, "test").unwrap().mac_enabled);
        snapshot(&db, &routes_toml(), "", "");
        db.execute("UPDATE policy_snapshots SET hash = 'bad' WHERE id = 3", [])
            .unwrap();
        assert!(routes(&db, "test").is_err());
        // A bundle the policy parser refuses: a role without offerings.
        snapshot(
            &db,
            &routes_toml().replace("[roles.plan]", "[roles.command]"),
            "",
            "",
        );
        assert!(routes(&db, "test").is_err());
        snapshot(&db, &routes_toml(), "", "");
        assert!(routes(&db, "test").is_ok());
        // An offering an older policy left active is not promoted.
        db.execute(
            "INSERT INTO offerings
                (id, harness, route, model_alias, model, effort, model_vendor, limit_owner, updated_at)
             VALUES ('claude.claude_plan.old.none','claude','claude_plan','old','old-model',NULL,
                 'anthropic','anthropic:subscription',1)",
            [],
        )
        .unwrap();
        assert!(routes(&db, "test").is_err());
        db.execute("DELETE FROM offerings WHERE model_alias = 'old'", [])
            .unwrap();
        assert!(routes(&db, "test").is_ok());
        for change in [
            "in_config = 0",
            "in_config = 1, model = 'changed'",
            "model = 'test-model', limit_owner = 'other'",
        ] {
            db.execute(
                &format!("UPDATE offerings SET {change} WHERE harness = 'codex'"),
                [],
            )
            .unwrap();
            assert!(routes(&db, "test").is_err());
        }
    }

    /// Codex offerings the policy parser refuses give no routes, even with a registry row
    /// that agrees: an API route, a missing effort, one Codex lacks, another vendor.
    #[test]
    fn refused_codex_offerings_give_no_routes_even_when_the_registry_agrees() {
        let wrong_vendor = ALIASES.replace(r#"vendor = "openai""#, r#"vendor = "google""#);
        for (writer, aliases, row) in [
            (
                WRITER.replace("codex_chatgpt", "openai_api"),
                ALIASES,
                "route = 'openai_api', id = 'codex.openai_api.writer.high'",
            ),
            (
                WRITER.replace(r#", effort = "high""#, ""),
                ALIASES,
                "effort = NULL, id = 'codex.codex_chatgpt.writer.none'",
            ),
            (
                WRITER.replace(r#""high""#, r#""max""#),
                ALIASES,
                "effort = 'max', id = 'codex.codex_chatgpt.writer.max'",
            ),
            (
                WRITER.to_string(),
                wrong_vendor.as_str(),
                "model_vendor = 'google'",
            ),
        ] {
            let db = fixture();
            let files = Files::from([
                ("routes.toml".into(), routes_toml().replace(WRITER, &writer)),
                ("aliases.toml".into(), aliases.into()),
                ("hosts.toml".into(), String::new()),
                ("policy.toml".into(), String::new()),
                ("rubrics/default.md".into(), "x\n".into()),
            ]);
            db.execute(
                "INSERT INTO policy_snapshots(hash, files, applied_at) VALUES (?, ?, 1)",
                (bundle_hash(&files), serde_json::to_string(&files).unwrap()),
            )
            .unwrap();
            db.execute(
                &format!("UPDATE offerings SET {row} WHERE harness = 'codex'"),
                [],
            )
            .unwrap();
            assert!(routes(&db, "test").is_err(), "{writer}");
        }
    }

    /// The policy parser takes an alias ending in a line break, as the reference does, but
    /// the offering id it makes is no event subject: no route is given for it, even with a
    /// registry row that agrees. The same alias without the line break still gives routes.
    #[test]
    fn an_alias_ending_in_a_line_break_gives_no_routes_even_when_the_registry_agrees() {
        let aliases = ALIASES.replace("[harness.codex.writer]", "[harness.codex.\"writer\\n\"]");
        let writer = WRITER.replace(r#"model = "writer""#, r#"model = "writer\n""#);
        let files = Files::from([
            ("routes.toml".into(), routes_toml().replace(WRITER, &writer)),
            ("aliases.toml".into(), aliases),
            ("hosts.toml".into(), String::new()),
            ("policy.toml".into(), String::new()),
            ("rubrics/default.md".into(), "x\n".into()),
        ]);
        let config = parse_control(&files).unwrap();
        let id = "codex.codex_chatgpt.writer\n.high";
        assert!(config.offerings().iter().any(|o| o.id == id));
        assert!(!events::subject_ok("offering", id));
        let db = fixture();
        db.execute(
            "INSERT INTO policy_snapshots(hash, files, applied_at) VALUES (?, ?, 1)",
            (bundle_hash(&files), serde_json::to_string(&files).unwrap()),
        )
        .unwrap();
        db.execute(
            "UPDATE offerings SET model_alias = 'writer' || char(10), id = ? WHERE harness = 'codex'",
            [id],
        )
        .unwrap();
        assert!(routes(&db, "test").is_err());
        let db = fixture();
        snapshot(&db, &routes_toml(), "", "");
        assert_eq!(
            routes(&db, "test").unwrap().workers[0].id,
            "codex.codex_chatgpt.writer.high"
        );
    }

    fn parses() -> usize {
        PARSES.with(std::cell::Cell::get)
    }

    /// Reads of an unchanged row share the files decoded first and parse them once, and give
    /// what a first read gives.
    #[test]
    fn an_unchanged_snapshot_is_decoded_and_parsed_once() {
        let db = fixture();
        snapshot(&db, &routes_toml(), "", "");
        let recent = Recent::new();
        let before = parses();
        let first = applied(&db, "test", &recent).unwrap();
        for role in ["test", "build", "plan", "test"] {
            let again = applied(&db, role, &recent).unwrap();
            assert!(Arc::ptr_eq(&again.snapshot.files, &first.snapshot.files));
        }
        assert_eq!(parses() - before, 1);
        let fresh = applied(&db, "test", &Recent::new()).unwrap();
        assert!(fresh.snapshot == first.snapshot);
        assert_eq!(
            (fresh.workers, fresh.verifiers, fresh.all, fresh.mode),
            (first.workers, first.verifiers, first.all, first.mode)
        );
    }

    /// A policy applied anew is read at once; one applied before it and kept is not parsed
    /// again.
    #[test]
    fn a_new_snapshot_is_read_at_once() {
        let db = fixture();
        let recent = Recent::new();
        let before = parses();
        for (mode, want) in [
            ("normal", Mode::Normal),
            ("max", Mode::Max),
            ("normal", Mode::Normal),
        ] {
            snapshot(
                &db,
                &routes_toml(),
                "",
                &format!("[memory]\nmode = '{mode}'\n"),
            );
            assert_eq!(
                applied(&db, "test", &recent).map(|c| c.mode),
                Some(want),
                "{mode}"
            );
        }
        assert_eq!(parses() - before, 2);
    }

    /// A row whose text or hash changed after it was checked is refused as before, even
    /// while the intact row is kept, and read again once restored.
    #[test]
    fn a_changed_row_is_refused_even_while_the_intact_one_is_kept() {
        let db = fixture();
        snapshot(&db, &routes_toml(), "", "");
        let (hash, raw): (String, String) = db
            .query_row("SELECT hash, files FROM policy_snapshots", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        let recent = Recent::new();
        assert!(applied(&db, "test", &recent).is_some());
        let mut files: Files = serde_json::from_str(&raw).unwrap();
        files.insert("rubrics/default.md".into(), "y\n".into());
        let (other_hash, other) = (bundle_hash(&files), serde_json::to_string(&files).unwrap());
        let set = |hash: &str, files: &str| {
            db.execute(
                "UPDATE policy_snapshots SET hash = ?, files = ?",
                (hash, files),
            )
            .unwrap();
        };
        // Other files under the kept hash, the kept files under another hash or under the
        // hash of the other files, and a text that is no bundle.
        for (h, f) in [
            (hash.as_str(), other.as_str()),
            ("bad", raw.as_str()),
            (other_hash.as_str(), raw.as_str()),
            (hash.as_str(), "{"),
        ] {
            set(h, f);
            assert!(applied(&db, "test", &recent).is_none(), "{h} {f}");
            assert!(routes(&db, "test").is_err(), "{h} {f}");
            assert!(snapshot_of(&db).is_none() && control_of(&db).is_none());
        }
        // The other files are a bundle the reader takes under their own hash.
        set(&other_hash, &other);
        assert!(applied(&db, "test", &recent).is_some());
        set(&hash, &raw);
        assert!(applied(&db, "test", &recent).is_some());
        assert!(routes(&db, "test").is_ok());
    }

    /// Only the rows read last are kept, newest first, here and in the rows all connections
    /// share.
    #[test]
    fn the_rows_kept_are_bounded() {
        let db = fixture();
        let recent = Recent::new();
        for n in 0..KEPT + 3 {
            snapshot(&db, &routes_toml(), "", &format!("# {n}\n"));
            assert!(applied(&db, "test", &recent).is_some());
            assert!(routes(&db, "test").is_ok());
        }
        let kept: Vec<String> = recent
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.files.as_ref().unwrap()["policy.toml"].clone())
            .collect();
        let newest: Vec<String> = (3..KEPT + 3).rev().map(|n| format!("# {n}\n")).collect();
        assert_eq!(kept, newest);
        assert!(RECENT.0.lock().unwrap().len() <= KEPT);
    }
}
