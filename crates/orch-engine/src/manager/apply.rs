//! The records of `orch policy apply` (DESIGN §19.3; port of the v4 reference
//! `Manager._plan` and `Manager._op_policy_apply` in `manager/ops.py`, up to the
//! `policy_applied` event).
//!
//! [`plan`] reads the control folder against the last applied snapshot, as `orch policy diff`
//! shows it. [`apply`] plans again and records the plan only when its hash is the one the
//! person looked at: the snapshot, the offerings, the hosts and the event, in one
//! transaction. An unchanged bundle records nothing. [`act`] answers the screen's
//! `control_apply` action with it.
//!
//! What the reference does after recording is not here: it loads the config again, checks R2
//! again, copies the policy into the adapters, asks for an agy login check and sets up new
//! `claude_plan` offerings. The Rust manager reads the applied snapshot each time it needs it
//! ([`super::applied`]); the other steps come with the parts they belong to.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::Path;

use orch_contract::{ActionParams, ActionRequest, ActionResponse, MessageKey};
use orch_store::policy::{self as records, Host};
use orch_store::routes::Offering as OfferingRow;
use orch_store::{Connection, StoreError};
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::{Map, Value, json};

use crate::control::{done, rejected};
use crate::events::{self, EmitError, Level};
use crate::policy::hosts::HostConfig;
use crate::policy::schema::{self, At, Problem, ProblemKind};
use crate::policy::snapshot::{ApplyError, ApplyPlan, Files, prepare_apply};
use crate::router::Offering;

/// What [`apply`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Applied {
    /// The bundle is the one applied last: nothing is recorded.
    Unchanged { hash: String },
    /// Recorded as this snapshot.
    Recorded { snapshot_id: i64, hash: String },
}

/// Why [`plan`] or [`apply`] recorded nothing.
#[derive(Debug)]
pub enum ApplyFailure {
    /// The folder or the bundle is refused, with its problems.
    Refused(Vec<Problem>),
    /// The folder could not be read.
    Io(io::Error),
    /// The files changed after the plan the person looked at (the reference's `CONFLICT`).
    Stale {
        planned: String,
        found: String,
    },
    Store(StoreError),
}

impl fmt::Display for ApplyFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApplyFailure::Refused(problems) => {
                write!(f, "control files refused ({} problems)", problems.len())
            }
            ApplyFailure::Io(e) => write!(f, "control folder unreadable: {e}"),
            ApplyFailure::Stale { planned, found } => {
                write!(f, "control files changed: planned {planned}, found {found}")
            }
            ApplyFailure::Store(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ApplyFailure {}

impl From<ApplyError> for ApplyFailure {
    fn from(e: ApplyError) -> Self {
        match e {
            ApplyError::Refused(problems) => ApplyFailure::Refused(problems),
            ApplyError::Io(e) => ApplyFailure::Io(e),
        }
    }
}

impl From<StoreError> for ApplyFailure {
    fn from(e: StoreError) -> Self {
        ApplyFailure::Store(e)
    }
}

/// The last applied control bundle, which the screens and settings actions read (§23.3, §32.2):
/// `None` before the first apply, or when that snapshot cannot be read.
#[must_use]
pub fn applied_config(conn: &Connection) -> Option<crate::policy::control::ControlConfig> {
    super::applied::control_of(conn).map(std::sync::Arc::unwrap_or_clone)
}

/// The routes the scheduler picks from for a card of `kind`, in the policy's order: the ones a
/// person may pin the card to. `None` before the first apply, or when that snapshot cannot be
/// read.
pub(crate) fn card_routes(conn: &Connection, kind: &str) -> Option<Vec<Offering>> {
    super::applied::control_of(conn)?;
    Some(super::applied::routes(conn, kind).map_or_else(|_| Vec::new(), |c| c.workers))
}

/// The `policy.toml` settings of the last applied snapshot, which the screens show (§32.2):
/// `None` before the first apply, or when that snapshot cannot be read.
#[must_use]
pub fn applied_policy(conn: &Connection) -> Option<schema::Policy> {
    super::applied::control_of(conn).map(|c| c.policy.clone())
}

/// The verify-share target a briefing made now is stored with: the applied policy's
/// `[quality] verify_share_target`, or the default when none is applied.
pub(super) fn verify_share_target(conn: &Connection) -> f64 {
    applied_policy(conn).map_or(crate::uxview::briefing::DEFAULT_VERIFY_SHARE_TARGET, |p| {
        p.quality.verify_share_target
    })
}

/// The plan for the control folder `dir` against the last applied snapshot
/// (`Manager._plan`).
///
/// # Errors
/// [`ApplyFailure::Refused`], [`ApplyFailure::Io`], or a database failure.
pub fn plan(conn: &Connection, dir: &Path) -> Result<ApplyPlan, ApplyFailure> {
    let last = records::latest_policy_snapshot(conn)?;
    let plan = prepare_apply(dir, last.as_ref().map(|s| &s.files))?;
    let mut problems = unnamed_offerings(&plan);
    problems.extend(unplanned_offerings(&plan));
    if problems.is_empty() {
        Ok(plan)
    } else {
        Err(ApplyFailure::Refused(problems))
    }
}

/// The policy parser takes an alias as the reference does, a final line break too, but an
/// offering id holding one is no event subject, and the reader gives no routes for a bundle
/// with one ([`super::applied`]). So the bundle is refused before anything is written, with
/// the check `emit` makes: one problem for each such alias, at its key in `aliases.toml`, as
/// the parser marks an alias name it does not take.
fn unnamed_offerings(plan: &ApplyPlan) -> Vec<Problem> {
    let mut problems: Vec<Problem> = Vec::new();
    for o in plan.config.offerings() {
        if events::subject_ok("offering", &o.id) {
            continue;
        }
        let problem = Problem {
            file: schema::ALIASES.to_string(),
            at: At::Key(format!("harness.{}.{}", o.harness, o.model_alias)),
            kind: ProblemKind::BadAliasName { got: None },
        };
        if !problems.contains(&problem) {
            problems.push(problem);
        }
    }
    problems
}

/// The harnesses whose adapter takes a planning call ([`super::cli::Adapter::invoke_plan`]).
/// Codex answers a read-only turn with a verdict only, so each of its plans would fail.
const PLANNERS: &[&str] = &["claude", "agy"];

/// One problem for each `[roles.plan]` offering that cannot plan. A snapshot applied before
/// still loads.
fn unplanned_offerings(plan: &ApplyPlan) -> Vec<Problem> {
    plan.config
        .role("plan")
        .iter()
        .enumerate()
        .filter(|(_, o)| !PLANNERS.contains(&o.harness.as_str()))
        .map(|(i, o)| Problem {
            file: schema::ROUTES.to_string(),
            at: At::Key(format!("roles.plan.offerings[{i}].harness")),
            kind: ProblemKind::NotOneOf {
                allowed: PLANNERS,
                got: o.harness.clone(),
            },
        })
        .collect()
}

/// Plans `dir` again and records it when its hash is `plan_hash` and it differs from the last
/// applied bundle.
///
/// # Errors
/// What [`plan`] refuses, [`ApplyFailure::Stale`] when the hash is another, or a database
/// failure (then nothing is recorded).
pub fn apply(
    conn: &mut Connection,
    dir: &Path,
    plan_hash: &str,
    now: f64,
) -> Result<Applied, ApplyFailure> {
    let plan = plan(conn, dir)?;
    if plan.hash != plan_hash {
        return Err(ApplyFailure::Stale {
            planned: plan_hash.to_string(),
            found: plan.hash,
        });
    }
    if !plan.changed {
        return Ok(Applied::Unchanged { hash: plan.hash });
    }
    let offerings = plan.config.offerings();
    let rows: Vec<OfferingRow<'_>> = offerings
        .iter()
        .map(|o| OfferingRow {
            id: &o.id,
            harness: &o.harness,
            route: &o.route,
            model_alias: &o.model_alias,
            model: &o.model,
            effort: o.effort.as_deref(),
            model_vendor: &o.model_vendor,
            limit_owner: &o.limit_owner,
        })
        .collect();
    // Places in the file's order; a place the order misses goes after, by id.
    let mut ids: Vec<String> = host_order(&plan.files);
    for id in plan.config.hosts.keys() {
        if !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    let configs: Vec<(&HostConfig, Value)> = ids
        .iter()
        .filter_map(|id| plan.config.hosts.get(id))
        .map(|h| (h, host_json(h)))
        .collect();
    let hosts: Vec<Host<'_>> = configs
        .iter()
        .map(|(h, config)| Host {
            id: &h.id,
            kind: h.kind.as_str(),
            enabled: h.enabled,
            config,
        })
        .collect();
    let hash = plan.hash.as_str();
    let snapshot_id = orch_store::write(conn, |tx| {
        let id = records::insert_policy_snapshot(tx, hash, &plan.files, now)?;
        records::upsert_offerings(tx, &rows, now)?;
        records::upsert_hosts(tx, &hosts, now)?;
        let payload = Map::from_iter([
            ("snapshot".to_string(), json!(id)),
            ("hash".to_string(), json!(hash.get(..16).unwrap_or(hash))),
        ]);
        events::emit(
            tx,
            "policy_applied",
            Level::Info,
            &BTreeMap::new(),
            &payload,
            now,
        )
        .map_err(|e| match e {
            EmitError::Store(e) => e,
            _ => StoreError::Invalid("invalid policy_applied event"),
        })?;
        Ok(id)
    })?;
    Ok(Applied::Recorded {
        snapshot_id,
        hash: plan.hash,
    })
}

/// A place as the reference stores it: `dataclasses.asdict` of its `HostConfig`.
fn host_json(h: &HostConfig) -> Value {
    json!({
        "id": h.id,
        "kind": h.kind.as_str(),
        "enabled": h.enabled,
        "memory_gib_hint": h.memory_gib_hint,
        "r2_image": h.r2_image,
        "ssh_target": h.ssh_target,
        "provider": h.provider,
        "usd_per_hour": h.usd_per_hour,
        "spot": h.spot,
        "managed": h.managed,
        "parent": h.parent,
        "agy_worker_users": h.agy_worker_users,
    })
}

/// The place ids of `hosts.toml` in the order the file first names them, which is the order
/// the reference's parsed dict keeps and so the order its `hosts` rows are first written in.
/// The config here keeps places by id; a text that does not read gives none.
fn host_order(files: &Files) -> Vec<String> {
    #[derive(Deserialize)]
    struct Doc {
        #[serde(default)]
        hosts: BTreeMap<toml::Spanned<String>, IgnoredAny>,
    }
    let Some(Ok(doc)) = files
        .get("hosts.toml")
        .map(|text| toml::from_str::<Doc>(text))
    else {
        return Vec::new();
    };
    let mut ids: Vec<toml::Spanned<String>> = doc.hosts.into_keys().collect();
    ids.sort_by_key(|id| id.span().start);
    ids.into_iter().map(toml::Spanned::into_inner).collect()
}

/// Answers a `control_apply` action (DESIGN §27.5; the reference's `_op_policy_apply`) on the
/// control folder `dir`. `None` for any other action. The request comes here after the confirm
/// gate: `control_apply` always takes the human-only modal (§27.5, [`crate::human::confirm`]).
///
/// The answers are the reference's: `done` when the plan is recorded or is the bundle applied
/// last (§27.5 gives the action no `result`), `rejected` with `conflict` when the folder's plan
/// is no longer `plan_hash` (the files changed after the person looked), and `rejected` with
/// `bad_request` when the bundle is refused. The refused bundle's problems are not in the
/// answer: the reference put them in its sentence, and the contract has no keys for them yet.
/// A request with a target is `bad_request` as well, since the action has none.
///
/// # Errors
/// An unreadable folder or a database failure, for the socket to answer `internal`; nothing is
/// recorded then.
pub fn act(
    conn: &mut Connection,
    dir: &Path,
    req: &ActionRequest,
    now: f64,
) -> Option<Result<ActionResponse, ApplyFailure>> {
    let ActionParams::ControlApply { plan_hash } = &req.params else {
        return None;
    };
    let id = req.request_id.clone();
    if req.target.is_some() {
        return Some(Ok(rejected(id, "bad_request", MessageKey::ErrorBadRequest)));
    }
    Some(match apply(conn, dir, plan_hash, now) {
        Ok(_) => Ok(done(id)),
        Err(ApplyFailure::Refused(_)) => {
            Ok(rejected(id, "bad_request", MessageKey::ErrorBadRequest))
        }
        Err(ApplyFailure::Stale { .. }) => Ok(rejected(id, "conflict", MessageKey::ErrorConflict)),
        Err(e) => Err(e),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use orch_contract::ids::Kind;
    use orch_contract::{ActionStatus, Expect, TargetRef};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn hosts_come_in_the_order_the_file_names_them() {
        for (text, want) in [
            (
                "[hosts.vm2]\nkind = 'vm'\n[hosts.mac]\nkind = 'mac'\n",
                vec!["vm2", "mac"],
            ),
            (
                "hosts.zeta.kind = 'vm'\n[hosts.alpha]\nkind = 'mac'\n",
                vec!["zeta", "alpha"],
            ),
            (
                "hosts = { b = { kind = 'vm' }, a = { kind = 'mac' } }\n",
                vec!["b", "a"],
            ),
            (
                "[hosts]\nm.kind = 'mac'\nd.kind = 'docker_local'\n",
                vec!["m", "d"],
            ),
            ("", vec![]),
            ("not toml [", vec![]),
        ] {
            let files = Files::from([("hosts.toml".to_string(), text.to_string())]);
            assert_eq!(host_order(&files), want, "{text}");
        }
        assert!(host_order(&Files::new()).is_empty());
    }

    pub(crate) const ROUTES: &str = "\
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

    pub(crate) fn folder(hosts: &str, routes: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(dir.path().join("rubrics")).unwrap();
        for (name, text) in [
            ("routes.toml", routes),
            ("aliases.toml", ALIASES),
            ("hosts.toml", hosts),
            ("policy.toml", ""),
            ("rubrics/default.md", "x\n"),
        ] {
            fs::write(dir.path().join(name), text).unwrap();
        }
        dir
    }

    pub(crate) fn db() -> Connection {
        let mut db = Connection::open_in_memory().unwrap();
        orch_store::migrate(&mut db).unwrap();
        db
    }

    pub(in crate::manager) fn rows(db: &Connection, sql: &str) -> Vec<String> {
        let mut stmt = db.prepare(sql).unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn an_apply_records_what_the_reader_then_reads() {
        let mut db = db();
        let hosts = "[hosts.box]\nkind = 'docker_local'\nmemory_gib_hint = 8\nr2_image = 'checks:1'\n\
                     [hosts.mac]\nkind = 'mac'\n";
        let dir = folder(hosts, ROUTES);
        assert!(super::super::applied::routes(&db, "test").is_err());

        let first = plan(&db, dir.path()).unwrap();
        assert!(first.changed);
        assert!(matches!(
            apply(&mut db, dir.path(), "another", 5.0),
            Err(ApplyFailure::Stale { .. })
        ));
        assert_eq!(
            rows(&db, "SELECT id FROM policy_snapshots"),
            Vec::<String>::new()
        );
        assert_eq!(
            apply(&mut db, dir.path(), &first.hash, 5.0).unwrap(),
            Applied::Recorded {
                snapshot_id: 1,
                hash: first.hash.clone()
            }
        );
        let config = super::super::applied::routes(&db, "test").unwrap();
        assert_eq!(config.workers[0].id, "codex.codex_chatgpt.writer.high");
        assert_eq!(
            rows(&db, "SELECT id || ' ' || config FROM hosts ORDER BY rowid"),
            [
                r#"box {"agy_worker_users":[],"enabled":false,"id":"box","kind":"docker_local","managed":false,"memory_gib_hint":8.0,"parent":null,"provider":null,"r2_image":"checks:1","spot":false,"ssh_target":null,"usd_per_hour":null}"#,
                r#"mac {"agy_worker_users":[],"enabled":true,"id":"mac","kind":"mac","managed":false,"memory_gib_hint":null,"parent":null,"provider":null,"r2_image":null,"spot":false,"ssh_target":null,"usd_per_hour":null}"#,
            ]
        );
        assert_eq!(
            rows(&db, "SELECT kind || ' ' || payload FROM events"),
            [format!(
                r#"policy_applied {{"hash":"{}","snapshot":1}}"#,
                &first.hash[..16]
            )]
        );
        assert_eq!(
            apply(&mut db, dir.path(), &first.hash, 6.0).unwrap(),
            Applied::Unchanged {
                hash: first.hash.clone()
            }
        );

        // The Codex writer leaves the test role and the Docker place leaves the file.
        let routes = ROUTES.replace(
            "harness = 'codex', route = 'codex_chatgpt', model = 'writer', effort = 'high'",
            "harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max'",
        );
        let next = folder("[hosts.mac]\nkind = 'mac'\n", &routes);
        let second = plan(&db, next.path()).unwrap();
        assert!(second.changed && second.diff_text.contains("codex"));
        assert!(matches!(
            apply(&mut db, next.path(), &second.hash, 7.0).unwrap(),
            Applied::Recorded { snapshot_id: 2, .. }
        ));
        assert_eq!(
            rows(
                &db,
                "SELECT id || ' ' || in_config FROM offerings ORDER BY rowid"
            ),
            [
                "claude.claude_plan.critic.max 1",
                "codex.codex_chatgpt.writer.high 0",
                "agy.google_plan.other.none 1",
            ]
        );
        assert_eq!(
            rows(
                &db,
                "SELECT id || ' ' || in_config FROM hosts ORDER BY rowid"
            ),
            ["box 0", "mac 1"]
        );
        assert_eq!(
            super::super::applied::routes(&db, "test").unwrap().workers[0].id,
            "claude.claude_plan.critic.max"
        );
    }

    /// Every row of `table`, each column quoted, in row order.
    fn dump(db: &Connection, table: &str) -> Vec<String> {
        let columns = rows(
            db,
            &format!("SELECT name FROM pragma_table_info('{table}')"),
        );
        assert!(!columns.is_empty(), "{table}");
        let row = columns
            .iter()
            .map(|c| format!("quote({c})"))
            .collect::<Vec<_>>()
            .join(" || '|' || ");
        rows(db, &format!("SELECT {row} FROM {table} ORDER BY rowid"))
    }

    /// The parser takes an alias ending in a line break, as the reference does, but the
    /// offering id it makes is no event subject (#181). After a sound apply, a folder that
    /// brings one is refused, even with its own hash: the snapshot, offerings, places and
    /// events stay as they were, and the test role still reads its route.
    #[test]
    fn an_alias_no_event_can_name_is_refused_and_what_was_applied_stays() {
        let mut db = db();
        let hosts = "[hosts.box]\nkind = 'docker_local'\nr2_image = 'checks:1'\n[hosts.mac]\nkind = 'mac'\n";
        let dir = folder(hosts, ROUTES);
        let first = plan(&db, dir.path()).unwrap();
        apply(&mut db, dir.path(), &first.hash, 5.0).unwrap();
        let tables = ["policy_snapshots", "offerings", "hosts", "events"];
        let before: Vec<Vec<String>> = tables.iter().map(|t| dump(&db, t)).collect();
        assert_eq!(
            before.iter().map(Vec::len).collect::<Vec<_>>(),
            [1, 3, 2, 1]
        );

        let aliases = ALIASES.replace("[harness.codex.writer]", r#"[harness.codex."writer\n"]"#);
        // The chore role takes the alias too, with another effort: two offerings, one alias.
        let routes = ROUTES.replace("model = 'writer'", r#"model = "writer\n""#).replace(
            "[roles.chore]\nofferings = [{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' }]",
            "[roles.chore]\nofferings = [{ harness = 'codex', route = 'codex_chatgpt', model = \"writer\\n\", effort = 'low' }]",
        );
        let bad = folder(hosts, &routes);
        fs::write(bad.path().join("aliases.toml"), aliases).unwrap();
        let id = "codex.codex_chatgpt.writer\n.high";
        let last = records::latest_policy_snapshot(&db).unwrap().unwrap();
        let parsed = prepare_apply(bad.path(), Some(&last.files)).unwrap();
        assert!(parsed.changed);
        let ids: Vec<String> = parsed
            .config
            .offerings()
            .into_iter()
            .map(|o| o.id)
            .collect();
        assert!(ids.iter().any(|i| i == id), "{ids:?}");
        assert!(
            ids.iter().any(|i| i == "codex.codex_chatgpt.writer\n.low"),
            "{ids:?}"
        );
        assert!(!events::subject_ok("offering", id));

        let want = [Problem {
            file: "aliases.toml".to_string(),
            at: At::Key("harness.codex.writer\n".to_string()),
            kind: ProblemKind::BadAliasName { got: None },
        }];
        let Err(ApplyFailure::Refused(problems)) = plan(&db, bad.path()) else {
            panic!("the plan is refused");
        };
        assert_eq!(problems, want);
        let Err(ApplyFailure::Refused(problems)) = apply(&mut db, bad.path(), &parsed.hash, 6.0)
        else {
            panic!("the apply is refused");
        };
        assert_eq!(problems, want);
        let after: Vec<Vec<String>> = tables.iter().map(|t| dump(&db, t)).collect();
        assert_eq!(after, before);
        assert_eq!(
            super::super::applied::routes(&db, "test").unwrap().workers[0].id,
            "codex.codex_chatgpt.writer.high"
        );
    }

    #[test]
    fn a_codex_planner_is_refused_with_its_place() {
        let mut db = db();
        let codex = "offerings = [{ harness = 'codex', route = 'codex_chatgpt', model = 'writer', effort = 'high' }]";
        let claude = "offerings = [{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' }]";
        let routes = ROUTES.replace(
            &format!("[roles.plan]\n{claude}"),
            &format!("[roles.plan]\n{codex}"),
        );
        assert_ne!(routes, ROUTES);
        let dir = folder("[hosts.mac]\nkind = 'mac'\n", &routes);
        let Err(ApplyFailure::Refused(problems)) = plan(&db, dir.path()) else {
            panic!("Codex cannot plan");
        };
        assert_eq!(
            problems,
            [Problem {
                file: "routes.toml".to_string(),
                at: At::Key("roles.plan.offerings[0].harness".to_string()),
                kind: ProblemKind::NotOneOf {
                    allowed: &["claude", "agy"],
                    got: "codex".to_string(),
                },
            }]
        );
        // The other roles take it.
        let dir = folder("[hosts.mac]\nkind = 'mac'\n", ROUTES);
        let hash = plan(&db, dir.path()).unwrap().hash;
        apply(&mut db, dir.path(), &hash, 1.0).unwrap();
    }

    #[test]
    fn a_refused_folder_records_nothing() {
        let mut db = db();
        let dir = folder("[hosts.mac]\nkind = 'mac'\n", "[roles.plan]\n");
        let Err(ApplyFailure::Refused(problems)) = apply(&mut db, dir.path(), "x", 1.0) else {
            panic!("a bundle without roles is refused");
        };
        assert!(!problems.is_empty());
        let missing = dir.path().join("gone");
        assert!(matches!(
            plan(&db, &missing),
            Err(ApplyFailure::Refused(p)) if p.iter().any(|p| p.kind.code() == "dir_missing")
        ));
        assert_eq!(
            rows(&db, "SELECT count(*) || '' FROM policy_snapshots"),
            ["0"]
        );
        assert_eq!(rows(&db, "SELECT count(*) || '' FROM events"), ["0"]);
    }

    fn control_apply(plan_hash: &str) -> ActionRequest {
        let params = ActionParams::ControlApply {
            plan_hash: plan_hash.to_string(),
        };
        ActionRequest {
            request_id: "r1".to_string(),
            action: params.action(),
            item_id: None,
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

    fn answer(r: &ActionResponse) -> (ActionStatus, Option<&str>) {
        (r.status, r.error.as_ref().map(|e| e.code.as_str()))
    }

    #[test]
    fn a_control_apply_answers_as_the_reference_does() {
        let mut db = db();
        let dir = folder("[hosts.mac]\nkind = 'mac'\n", ROUTES);
        let hash = plan(&db, dir.path()).unwrap().hash;
        let snapshots = |db: &Connection| rows(db, "SELECT count(*) || '' FROM policy_snapshots");

        // The files changed after the person looked: nothing is recorded.
        let r = act(&mut db, dir.path(), &control_apply(&"0".repeat(64)), 1.0)
            .unwrap()
            .unwrap();
        assert_eq!(answer(&r), (ActionStatus::Rejected, Some("conflict")));
        assert_eq!(r.error.unwrap().message.key, MessageKey::ErrorConflict);
        assert_eq!(snapshots(&db), ["0"]);

        // A request with a target: the action has none.
        let mut aimed = control_apply(&hash);
        aimed.target = Some(TargetRef::new(Kind::Card, "C00001").unwrap());
        let r = act(&mut db, dir.path(), &aimed, 1.5).unwrap().unwrap();
        assert_eq!(answer(&r), (ActionStatus::Rejected, Some("bad_request")));
        assert_eq!(snapshots(&db), ["0"]);

        let r = act(&mut db, dir.path(), &control_apply(&hash), 2.0)
            .unwrap()
            .unwrap();
        assert_eq!(answer(&r), (ActionStatus::Done, None));
        assert_eq!((r.request_id.as_str(), r.result.is_none()), ("r1", true));
        assert_eq!(snapshots(&db), ["1"]);
        // The same plan again is the bundle applied last: done, and nothing more recorded.
        let r = act(&mut db, dir.path(), &control_apply(&hash), 3.0)
            .unwrap()
            .unwrap();
        assert_eq!(answer(&r), (ActionStatus::Done, None));
        assert_eq!(snapshots(&db), ["1"]);

        let refused = folder("[hosts.mac]\nkind = 'mac'\n", "[roles.plan]\n");
        let r = act(&mut db, refused.path(), &control_apply(&hash), 4.0)
            .unwrap()
            .unwrap();
        assert_eq!(answer(&r), (ActionStatus::Rejected, Some("bad_request")));
        assert_eq!(r.error.unwrap().message.key, MessageKey::ErrorBadRequest);
        assert_eq!(snapshots(&db), ["1"]);

        // Any other action is not this one's.
        let mut other = control_apply(&hash);
        other.params = ActionParams::Pause {
            scope: "all".to_string(),
            target: None,
        };
        assert!(act(&mut db, dir.path(), &other, 5.0).is_none());
    }

    #[test]
    fn an_unreadable_folder_is_an_error_for_the_socket() {
        let mut db = db();
        let dir = folder("[hosts.mac]\nkind = 'mac'\n", ROUTES);
        let hash = plan(&db, dir.path()).unwrap().hash;
        // A folder it may not list is an error the reference lets out too.
        let rubrics = dir.path().join("rubrics");
        fs::set_permissions(&rubrics, fs::Permissions::from_mode(0o000)).unwrap();
        let got = act(&mut db, dir.path(), &control_apply(&hash), 1.0).unwrap();
        fs::set_permissions(&rubrics, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(got, Err(ApplyFailure::Io(_))), "{got:?}");
        assert_eq!(
            rows(&db, "SELECT count(*) || '' FROM policy_snapshots"),
            ["0"]
        );
    }
}
