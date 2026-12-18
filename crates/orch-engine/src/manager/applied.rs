//! Read the last applied worker and verifier routes. Never consult draft files
//! or promote an offering left over from an older policy.
//!
//! The snapshot is read as `orch policy apply` checked it, with the policy parser
//! ([`parse_control`], as the v4 reference's `Manager._load_config` does): a bundle it refuses
//! gives no routes.

use std::collections::BTreeMap;

use orch_store::Connection;

use super::engine::{Error, Result};
use crate::admission::Mode;
use crate::events;
use crate::policy::control::parse_control;
use crate::policy::hosts::HostKind;
use crate::policy::schema::MemoryMode;
use crate::policy::snapshot::{Files, bundle_hash};
use crate::router::Offering;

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
    pub workers: Vec<Offering>,
    pub verifiers: Vec<Offering>,
    pub all: Vec<Offering>,
    pub mode: Mode,
    pub snapshot: Snapshot,
}

#[derive(PartialEq)]
pub(super) struct Snapshot {
    pub hash: String,
    pub files: Files,
    pub applied_at: f64,
}

// Reading an applied check policy does not depend on worker availability.
pub(super) fn snapshot_of(conn: &Connection) -> Option<Snapshot> {
    let (hash, raw, applied_at): (String, String, f64) = conn
        .query_row(
            "SELECT hash, files, applied_at FROM policy_snapshots ORDER BY id DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .ok()?;
    let files: Files = serde_json::from_str(&raw).ok()?;
    (hash == bundle_hash(&files)).then_some(Snapshot {
        hash,
        files,
        applied_at,
    })
}

fn applied(conn: &Connection, role: &str) -> Option<Config> {
    if !WORKER_ROLES.contains(&role) {
        return None;
    }
    let snapshot = snapshot_of(conn)?;
    let config = parse_control(&snapshot.files).ok()?;
    // hosts.toml `[hosts.mac] enabled = false` closes Mac admission.
    if config
        .hosts
        .values()
        .any(|h| h.kind == HostKind::Mac && !h.enabled)
    {
        return None;
    }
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
        workers: config.role(role).to_vec(),
        verifiers: config.role("verify").to_vec(),
        all: active.into_values().collect(),
        mode: match config.policy.memory.mode {
            MemoryMode::Max => Mode::Max,
            MemoryMode::Normal => Mode::Normal,
        },
        snapshot,
    })
}

pub(super) fn routes(conn: &Connection, role: &str) -> Result<Config> {
    applied(conn, role).ok_or(Error::Invalid("applied worker routes unavailable"))
}

#[cfg(test)]
mod tests {
    use super::*;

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
            ..
        } = routes(&db, "test").unwrap();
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
        assert!(routes(&db, "test").is_ok());
        snapshot(
            &db,
            &routes_toml(),
            "[hosts.mac]\nkind = \"mac\"\nenabled = false",
            "",
        );
        assert!(routes(&db, "test").is_err());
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
}
