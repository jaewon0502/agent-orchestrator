//! Read the last applied worker and verifier routes. Never consult draft files
//! or promote an offering left over from an older policy.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use orch_store::Connection;
use regex::Regex;
use serde::Deserialize;

use super::engine::{Error, Result};
use crate::admission::Mode;
use crate::pystr::py_strip;
use crate::router::Offering;

type Files = BTreeMap<String, String>;
const WORKER_ROLES: [&str; 4] = ["plan", "test", "build", "chore"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Routes {
    roles: BTreeMap<String, Role>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Role {
    offerings: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    harness: String,
    route: String,
    model: String,
    effort: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Aliases {
    harness: BTreeMap<String, BTreeMap<String, Alias>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Alias {
    model: String,
    vendor: String,
}

// control/snapshot.py: JSON of sorted [name, text] pairs, including rubrics.
fn bundle_hash(files: &Files) -> Option<String> {
    let pairs = serde_json::to_vec(&files.iter().collect::<Vec<_>>()).ok()?;
    Some(crate::hex::sha256(pairs))
}

fn mac_enabled(files: &Files) -> Option<bool> {
    let Some(text) = files.get("hosts.toml") else {
        return Some(true);
    };
    let doc: toml::Table = toml::from_str(text).ok()?;
    if let Some(hosts) = doc.get("hosts") {
        for (id, host) in hosts.as_table()? {
            let host = host.as_table()?;
            let kind = match host.get("kind") {
                Some(value) => value.as_str()?,
                None => id,
            };
            if id == "mac" && kind != "mac" {
                return None;
            }
            if kind == "mac"
                && let Some(enabled) = host.get("enabled")
                && !enabled.as_bool()?
            {
                return Some(false);
            }
        }
    }
    Some(true)
}

impl Entry {
    fn resolve(self, aliases: &Aliases) -> Option<Offering> {
        static INVALID_MODEL: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"[\p{C}\p{Z}]").expect("non-printable characters"));
        let alias = aliases.harness.get(&self.harness)?.get(&self.model)?;
        let model = py_strip(&alias.model);
        if !(1..=64).contains(&self.model.len())
            || !self
                .model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            || model.is_empty()
            || model.starts_with('-')
            || INVALID_MODEL.is_match(model)
        {
            return None;
        }
        let owner = match (
            self.harness.as_str(),
            self.route.as_str(),
            alias.vendor.as_str(),
        ) {
            ("claude", "claude_plan", "anthropic") => "anthropic:subscription",
            ("agy", "google_plan", "google" | "anthropic") => "google:subscription",
            ("codex", "codex_chatgpt", "openai") => "openai:subscription",
            _ => return None,
        };
        match (self.harness.as_str(), self.effort.as_deref()) {
            (_, Some("low" | "medium" | "high" | "xhigh"))
            | ("codex", Some("none" | "minimal"))
            | ("claude" | "agy", None | Some("max")) => {}
            _ => return None,
        }
        Some(Offering {
            id: Offering::make_id(
                &self.harness,
                &self.route,
                &self.model,
                self.effort.as_deref(),
            ),
            harness: self.harness,
            route: self.route,
            model_alias: self.model,
            model: model.to_owned(),
            effort: self.effort,
            model_vendor: alias.vendor.clone(),
            limit_owner: owner.into(),
        })
    }
}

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

fn memory_mode(files: &Files) -> Option<Mode> {
    let Some(policy) = files.get("policy.toml") else {
        return Some(Mode::Max);
    };
    let doc: toml::Table = toml::from_str(policy).ok()?;
    let Some(memory) = doc.get("memory") else {
        return Some(Mode::Max);
    };
    match memory.as_table()?.get("mode") {
        None => Some(Mode::Max),
        Some(s) if s.as_str() == Some("max") => Some(Mode::Max),
        Some(s) if s.as_str() == Some("normal") => Some(Mode::Normal),
        _ => None,
    }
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
    (hash == bundle_hash(&files)?).then_some(Snapshot {
        hash,
        files,
        applied_at,
    })
}

fn applied(conn: &Connection, role: &str) -> Option<Config> {
    let snapshot = snapshot_of(conn)?;
    let files = &snapshot.files;
    if !WORKER_ROLES.contains(&role) || !mac_enabled(files)? {
        return None;
    }
    let routes: Routes = toml::from_str(files.get("routes.toml")?).ok()?;
    let aliases: Aliases = toml::from_str(files.get("aliases.toml")?).ok()?;
    // One row per distinct offering, shared by all its roles. The engine
    // checks disabled flags, stops and quota before choosing a route.
    let active = active_offerings(conn)?;
    let mut selected = BTreeMap::new();
    let mut configured = BTreeSet::new();
    for (name, values) in routes.roles {
        if !WORKER_ROLES.contains(&name.as_str())
            && !matches!(
                name.as_str(),
                "verify" | "command" | "command_lead" | "command_idle"
            )
        {
            return None;
        }
        let mut seen = BTreeSet::new();
        let mut ordered = Vec::new();
        for entry in values.offerings {
            let o = entry.resolve(&aliases)?;
            if active.get(&o.id) != Some(&o) || !seen.insert(o.id.clone()) {
                return None;
            }
            ordered.push(o);
        }
        if ordered.is_empty() {
            return None;
        }
        configured.extend(seen);
        selected.insert(name, ordered);
    }
    if configured.len() != active.len() {
        return None;
    }
    Some(Config {
        workers: selected.remove(role)?,
        verifiers: selected.remove("verify")?,
        all: active.into_values().collect(),
        mode: memory_mode(files)?,
        snapshot,
    })
}

pub(super) fn routes(conn: &Connection, role: &str) -> Result<Config> {
    applied(conn, role).ok_or(Error::Invalid("applied worker routes unavailable"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROUTES: &str = r#"
        [roles.test]
        offerings = [
          { harness = "codex", route = "codex_chatgpt", model = "writer", effort = "high" },
          { harness = "agy", route = "google_plan", model = "other" },
        ]
        [roles.verify]
        offerings = [
          { harness = "agy", route = "google_plan", model = "other" },
          { harness = "claude", route = "claude_plan", model = "critic", effort = "max" },
        ]
    "#;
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

    const WRITER: &str =
        r#"{ harness = "codex", route = "codex_chatgpt", model = "writer", effort = "high" }"#;

    /// Per role, each entry's offering as this reader resolves it.
    type Here = BTreeMap<String, Vec<Option<Offering>>>;
    /// Per role, the policy parser's offerings, or its problem codes.
    type Parser = std::result::Result<BTreeMap<String, Vec<Offering>>, Vec<&'static str>>;

    /// What this reader and the policy parser that is to replace it (`policy::control`,
    /// DESIGN §19.3) make of a whole bundle.
    fn both_readers(aliases: &str, routes: &str) -> (Here, Parser) {
        let parsed: Aliases = toml::from_str(aliases).unwrap();
        let here = toml::from_str::<Routes>(routes)
            .unwrap()
            .roles
            .into_iter()
            .map(|(name, role)| {
                let items = role.offerings.into_iter().map(|e| e.resolve(&parsed));
                (name, items.collect())
            })
            .collect();
        let files: Files = [
            ("policy.toml", ""),
            ("hosts.toml", "[hosts.mac]\nkind = \"mac\"\n"),
            ("aliases.toml", aliases),
            ("routes.toml", routes),
            ("rubrics/default.md", "x\n"),
        ]
        .into_iter()
        .map(|(name, text)| (name.to_string(), text.to_string()))
        .collect();
        let parser = crate::policy::control::parse_control(&files)
            .map(|config| {
                config
                    .routes
                    .into_iter()
                    .map(|(role, items)| (role.to_string(), items))
                    .collect()
            })
            .map_err(|problems| problems.iter().map(|p| p.kind.code()).collect());
        (here, parser)
    }

    #[test]
    fn the_policy_parser_reads_codex_offerings_as_this_reader_does() {
        let critic =
            r#"{ harness = "claude", route = "claude_plan", model = "critic", effort = "max" }"#;
        let mut routes = ROUTES.to_string();
        for role in ["plan", "build", "chore"] {
            routes.push_str(&format!("[roles.{role}]\nofferings = [{critic}]\n"));
        }
        assert_eq!(routes.matches(WRITER).count(), 1);
        let (here, parser) = both_readers(ALIASES, &routes);
        let parser = parser.expect("a whole, good bundle");
        let here: BTreeMap<String, Vec<Offering>> = here
            .into_iter()
            .map(|(role, items)| (role, items.into_iter().map(Option::unwrap).collect()))
            .collect();
        assert_eq!(parser, here);
        let writer = &parser["test"][0];
        assert_eq!(writer.id, "codex.codex_chatgpt.writer.high");
        assert_eq!(writer.limit_owner, "openai:subscription");
        // Both refuse an API route, another vendor, a missing effort and one Codex lacks.
        let wrong_vendor = ALIASES.replace(r#"vendor = "openai""#, r#"vendor = "anthropic""#);
        for (aliases, writer, code) in [
            (
                ALIASES,
                WRITER.replace("codex_chatgpt", "openai_api"),
                "api_route",
            ),
            (&*wrong_vendor, WRITER.to_string(), "wrong_vendor"),
            (
                ALIASES,
                WRITER.replace(r#", effort = "high""#, ""),
                "effort_missing",
            ),
            (
                ALIASES,
                WRITER.replace(r#""high""#, r#""max""#),
                "unknown_effort",
            ),
        ] {
            let (here, parser) = both_readers(aliases, &routes.replace(WRITER, &writer));
            assert_eq!(here["test"][0], None, "{code}");
            // An alias with another vendor is left out, and its use reported missing too.
            assert!(parser.expect_err(code).contains(&code), "{code}");
        }
    }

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

    fn snapshot(db: &Connection, routes: &str, hosts: &str) {
        let files = Files::from([
            ("routes.toml".into(), routes.into()),
            ("aliases.toml".into(), ALIASES.into()),
            ("hosts.toml".into(), hosts.into()),
        ]);
        db.execute(
            "INSERT INTO policy_snapshots(hash, files, applied_at) VALUES (?, ?, 1)",
            (
                bundle_hash(&files).unwrap(),
                serde_json::to_string(&files).unwrap(),
            ),
        )
        .unwrap();
    }

    #[test]
    fn admission_uses_the_applied_memory_mode() {
        let mut files = Files::new();
        for (v, want) in [
            ("normal", Some(Mode::Normal)),
            ("max", Some(Mode::Max)),
            ("unrecognized", None),
        ] {
            files.insert("policy.toml".into(), format!("[memory]\nmode='{v}'"));
            assert_eq!(memory_mode(&files), want);
        }
    }

    #[test]
    fn bundle_matches_python_including_non_ascii_rubrics() {
        let files = Files::from([
            ("rubrics/example.md".into(), "café\n".into()),
            ("policy.toml".into(), "# \"ok\"\n".into()),
        ]);
        assert_eq!(
            bundle_hash(&files).unwrap(),
            "e3a29091756128827c2c1af624c1c6d6a25c413ff884897b08997a43065a9b5e"
        );
    }

    #[test]
    fn ordered_applied_roles_include_disabled_routes_for_the_scheduler() {
        let db = fixture();
        assert!(routes(&db, "test").is_err());
        snapshot(&db, ROUTES, "[hosts.mac]\nenabled = true");
        db.execute_batch("PRAGMA query_only = ON").unwrap();
        let Config {
            workers,
            verifiers,
            mode,
            ..
        } = routes(&db, "test").unwrap();
        assert_eq!(mode, Mode::Max);
        assert_eq!(workers[0].model, "test-model");
        assert_eq!(workers[1], verifiers[0]);
        assert_eq!(verifiers[1].model, "critic-model");
        assert!(routes(&db, "verify").is_err());
        assert!(routes(&db, "build").is_err());
    }

    #[test]
    fn latest_snapshot_must_be_intact_and_consistent_with_active_rows() {
        let db = fixture();
        snapshot(&db, ROUTES, "");
        assert!(routes(&db, "test").is_ok());
        snapshot(&db, ROUTES, "[hosts.mac]\nenabled = false");
        assert!(routes(&db, "test").is_err());
        snapshot(&db, ROUTES, "");
        db.execute("UPDATE policy_snapshots SET hash = 'bad' WHERE id = 3", [])
            .unwrap();
        assert!(routes(&db, "test").is_err());
        snapshot(&db, ROUTES, "");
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

    #[test]
    fn codex_requires_its_own_vendor_and_an_explicit_effort() {
        let entry = || {
            let mut config: Routes = toml::from_str(ROUTES).unwrap();
            config.roles.remove("test").unwrap().offerings.remove(0)
        };
        let aliases: Aliases = toml::from_str(ALIASES).unwrap();
        let no_effort = Entry {
            effort: None,
            ..entry()
        };
        assert!(no_effort.resolve(&aliases).is_none());
        let wrong_vendor = ALIASES.replace("openai", "google");
        assert!(
            entry()
                .resolve(&toml::from_str(&wrong_vendor).unwrap())
                .is_none()
        );
    }

    #[test]
    fn api_route_is_refused_even_when_the_registry_agrees() {
        let db = fixture();
        snapshot(&db, &ROUTES.replace("codex_chatgpt", "openai_api"), "");
        db.execute(
            "UPDATE offerings SET route = 'openai_api', id = 'codex.openai_api.writer.high'
                    WHERE harness = 'codex'",
            [],
        )
        .unwrap();
        assert!(routes(&db, "test").is_err());
    }
}
