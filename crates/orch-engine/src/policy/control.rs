//! The whole control bundle (DESIGN §19; port of the v4 reference
//! `src/orch/control/schema.py`: `ControlConfig`, `parse_control`, `apply_problems`).
//!
//! [`parse_control`] checks a bundle (file name to text, as the control folder reader reads
//! it) and builds a [`ControlConfig`], or returns every problem it found. [`apply_problems`]
//! are the checks `orch policy diff|apply` and setup step 4 add on top: an applied snapshot
//! from before them still loads, so they are not part of [`parse_control`].
//!
//! The rules are those of [`super::schema`]. Files, places and aliases come in key order,
//! where the reference keeps the bundle's and the files' order; so do the two places an
//! alias problem names.

use std::collections::BTreeMap;

use sha2::{Digest, Sha256};
use toml::Table;

use super::hosts::{HostConfig, parse_hosts};
use super::routes::{
    Alias, Aliases, COMMANDER_ROLES, ROLE_NAMES, alias_name, parse_aliases, parse_routes,
    resolve_offerings,
};
use super::schema::{
    ALIASES, At, HOSTS, POLICY, Policy, Problem, ProblemKind, ROUTES, TOML_FILES, parse_policy,
    push, read_toml, secret_scan,
};
use crate::router::{Offering, lacks_cross_verifier, same_model};

/// The folder of the judge's rubrics in a bundle.
pub const RUBRIC_DIR: &str = "rubrics";
/// The rubric a judge falls back to; every bundle has it (P1a-DEFAULT).
pub const DEFAULT_RUBRIC: &str = "default";
/// Worker roles whose output a verify offering must be able to judge with another model
/// (§8.4 decision 3, DN-24).
pub const JUDGED_ROLES: [&str; 3] = ["build", "test", "chore"];

/// A rubric's file name in a bundle.
#[must_use]
pub fn rubric_file(name: &str) -> String {
    format!("{RUBRIC_DIR}/{name}.md")
}

/// A checked bundle.
#[derive(Clone, Debug, PartialEq)]
pub struct ControlConfig {
    pub policy: Policy,
    /// Every role of [`ROLE_NAMES`], in that order, with its offerings.
    pub routes: Vec<(&'static str, Vec<Offering>)>,
    /// The roles of [`COMMANDER_ROLES`] that the bundle names. Checked, unused in P1a.
    pub commander_routes: Vec<(&'static str, Vec<Offering>)>,
    pub hosts: BTreeMap<String, HostConfig>,
    pub aliases: Aliases,
    /// Rubric name (without `.md`) to its text.
    pub rubrics: BTreeMap<String, String>,
}

impl ControlConfig {
    /// The offerings of a role of [`ROLE_NAMES`]; none for another name.
    #[must_use]
    pub fn role(&self, role: &str) -> &[Offering] {
        self.routes
            .iter()
            .find(|(r, _)| *r == role)
            .map_or(&[], |(_, items)| items.as_slice())
    }

    /// The offerings that may run for a role: only the pinned one where `[parser.pins]` names
    /// it (§23.3).
    pub fn selectable(&self, role: &str) -> impl Iterator<Item = &Offering> {
        let pin = self.policy.parser.pins.get(role);
        self.role(role)
            .iter()
            .filter(move |o| pin.is_none_or(|id| o.id == *id))
    }

    /// Every distinct offering, the first of each id, in `routes.toml` order: the routing
    /// roles, then the commander roles.
    #[must_use]
    pub fn offerings(&self) -> Vec<Offering> {
        let mut out: Vec<Offering> = Vec::new();
        for (_, items) in self.routes.iter().chain(&self.commander_routes) {
            for o in items {
                if !out.iter().any(|seen| seen.id == o.id) {
                    out.push(o.clone());
                }
            }
        }
        out
    }

    /// [`rubric_version`] of the bundle's rubric `name`; `None` for a rubric the bundle does
    /// not have.
    #[must_use]
    pub fn rubric_version(&self, name: &str) -> Option<String> {
        Some(rubric_version(name, self.rubrics.get(name)?))
    }
}

/// `<name>@<first 12 hex digits of the text's SHA-256>`, the `rubric_version` a verdict
/// records for the rubric it was judged by (§8.5, control/schema.py `rubric_version`).
#[must_use]
pub fn rubric_version(name: &str, text: &str) -> String {
    let hex: String = Sha256::digest(text.as_bytes())
        .iter()
        .take(6)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{name}@{hex}")
}

/// Checks a bundle and builds its config: the TOML files (a missing or unreadable one is
/// one problem, and the checks that need it are not run), a secret scan of every file, the
/// alias resolution, and the rubrics (`rubrics/<name>.md`; [`DEFAULT_RUBRIC`] must be there).
///
/// # Errors
///
/// Every problem found, when there is one, each once: of two equal problems (one key the
/// file names twice, as a quoted key and in its table) the first stays, as the reference's
/// `ControlError` keeps the first of equal errors.
pub fn parse_control(files: &BTreeMap<String, String>) -> Result<ControlConfig, Vec<Problem>> {
    let mut problems = Vec::new();
    let mut docs: BTreeMap<&str, Table> = BTreeMap::new();
    for name in TOML_FILES {
        let Some(text) = files.get(name) else {
            push(&mut problems, name, At::File, ProblemKind::FileMissing);
            continue;
        };
        if let Some(doc) = read_toml(name, text, &mut problems) {
            docs.insert(name, doc);
        }
    }
    for (name, text) in files {
        secret_scan(name, text, &mut problems);
    }
    let policy = docs
        .get(POLICY)
        .map_or_else(Policy::default, |d| parse_policy(d, &mut problems));
    let entries = docs
        .get(ROUTES)
        .map(|d| parse_routes(d, &mut problems))
        .unwrap_or_default();
    let hosts = docs
        .get(HOSTS)
        .map(|d| parse_hosts(d, &mut problems))
        .unwrap_or_default();
    let aliases = docs
        .get(ALIASES)
        .map(|d| parse_aliases(d, &mut problems))
        .unwrap_or_default();
    let resolved = if docs.contains_key(ALIASES) {
        resolve_offerings(&entries, &aliases, &mut problems)
    } else {
        Vec::new()
    };
    // A pin names an offering of its role (§32.2 `parser.pins`); checked only on routes and
    // aliases that have no problem of their own, which leave the offerings unknown.
    if !problems
        .iter()
        .any(|p| p.file == ROUTES || p.file == ALIASES)
    {
        for (role, id) in &policy.parser.pins {
            let offered = resolved
                .iter()
                .find(|(r, _)| *r == role.as_str())
                .is_some_and(|(_, items)| items.iter().any(|o| &o.id == id));
            if !offered {
                push(
                    &mut problems,
                    POLICY,
                    At::Key(format!("parser.pins.{role}")),
                    ProblemKind::PinNotInRole {
                        offering: id.clone(),
                    },
                );
            }
        }
    }
    let mut rubrics = BTreeMap::new();
    let prefix = format!("{RUBRIC_DIR}/");
    for (name, text) in files {
        let Some(stem) = name
            .strip_prefix(&prefix)
            .and_then(|rest| rest.strip_suffix(".md"))
        else {
            continue;
        };
        if !alias_name(stem) {
            push(&mut problems, name, At::File, ProblemKind::BadRubricName);
            continue;
        }
        rubrics.insert(stem.to_string(), text.clone());
    }
    if !rubrics.contains_key(DEFAULT_RUBRIC) {
        push(
            &mut problems,
            &rubric_file(DEFAULT_RUBRIC),
            At::File,
            ProblemKind::DefaultRubricMissing,
        );
    }
    if !problems.is_empty() {
        return Err(first_of_each(problems));
    }
    let of = |role: &str| {
        resolved
            .iter()
            .find(|(r, _)| *r == role)
            .map(|(_, items)| items.clone())
    };
    Ok(ControlConfig {
        policy,
        routes: ROLE_NAMES
            .iter()
            .map(|&r| (r, of(r).unwrap_or_default()))
            .collect(),
        commander_routes: COMMANDER_ROLES
            .iter()
            .filter_map(|&r| of(r).map(|items| (r, items)))
            .collect(),
        hosts,
        aliases,
        rubrics,
    })
}

/// `problems` without the repeats of an equal one, in order.
fn first_of_each(problems: Vec<Problem>) -> Vec<Problem> {
    let mut out: Vec<Problem> = Vec::with_capacity(problems.len());
    for p in problems {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// The problems `orch policy diff|apply` and setup step 4 refuse on top of
/// [`parse_control`]:
/// - DN-04: two aliases naming the same model ([`same_model`]) with different vendors. No
///   table of model-name prefixes (§4.1): an agy alias that names another Claude model and
///   calls it `google` is a label error the code takes.
/// - DN-24: a build, test or chore offering with no verify offering of another model
///   (aliases resolved): no verdict on its output could merge (decision 3), which the
///   manager would otherwise learn only after a paid attempt and its R2 checks. A setup with
///   no second model at all is taken: the person accepts that goal by goal (§23.1), and no
///   build starts before.
#[must_use]
pub fn apply_problems(config: &ControlConfig) -> Vec<Problem> {
    let mut problems = Vec::new();
    let named: Vec<(String, &Alias)> = config
        .aliases
        .iter()
        .flat_map(|(harness, per)| {
            per.iter()
                .filter(|(_, a)| !a.model.is_empty())
                .map(move |(name, a)| (format!("harness.{harness}.{name}"), a))
        })
        .collect();
    for (i, (place, a)) in named.iter().enumerate() {
        for (other, b) in &named[i + 1..] {
            if a.vendor != b.vendor && same_model(&a.model, &b.model) {
                push(
                    &mut problems,
                    ALIASES,
                    At::Key(place.clone()),
                    ProblemKind::SameModelOtherVendor {
                        other: other.clone(),
                        models: [a.model.clone(), b.model.clone()],
                        vendors: [a.vendor.clone(), b.vendor.clone()],
                    },
                );
            }
        }
    }
    let offerings = config.offerings();
    let one_model = offerings.iter().all(|o| {
        o.model_vendor == offerings[0].model_vendor && same_model(&o.model, &offerings[0].model)
    });
    if one_model {
        return problems;
    }
    let verifiers = config.role("verify");
    for role in JUDGED_ROLES {
        for o in config.role(role) {
            if lacks_cross_verifier(o, verifiers) {
                push(
                    &mut problems,
                    ROUTES,
                    At::Key(format!("roles.{role}")),
                    ProblemKind::NoCrossVerifier {
                        offering: o.id.clone(),
                        model: o.model.clone(),
                    },
                );
            }
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALIASES_OK: &str = "[harness.claude.opus]\nmodel = \"claude-opus-5-5\"\nvendor = \"anthropic\"\n\
        [harness.agy.gpro]\nmodel = \"gemini-3-pro\"\nvendor = \"google\"\n";

    fn routes(verify: &str, extra: &str) -> String {
        let mut text = String::new();
        for role in ROLE_NAMES {
            let offerings = if role == "verify" {
                verify.to_string()
            } else {
                "{ harness = \"claude\", route = \"claude_plan\", model = \"opus\" }".to_string()
            };
            text.push_str(&format!("[roles.{role}]\nofferings = [{offerings}]\n"));
        }
        text + extra
    }

    const VERIFY_BOTH: &str = "{ harness = \"agy\", route = \"google_plan\", model = \"gpro\" }, \
        { harness = \"claude\", route = \"claude_plan\", model = \"opus\", effort = \"high\" }";

    fn bundle(files: &[(&str, &str)]) -> BTreeMap<String, String> {
        files
            .iter()
            .map(|(n, t)| ((*n).to_string(), (*t).to_string()))
            .collect()
    }

    fn good(routes_text: &str) -> BTreeMap<String, String> {
        bundle(&[
            (POLICY, ""),
            (ROUTES, routes_text),
            (HOSTS, "[hosts.mac]\nkind = \"mac\"\n"),
            (ALIASES, ALIASES_OK),
            ("rubrics/default.md", "judge"),
            ("rubrics/strict.md", "judge harder"),
            ("notes/x.md", "not a rubric"),
        ])
    }

    fn codes(problems: &[Problem]) -> Vec<(String, At, &'static str)> {
        let mut v: Vec<_> = problems
            .iter()
            .map(|p| (p.file.clone(), p.at.clone(), p.kind.code()))
            .collect();
        v.sort();
        v
    }

    fn file(name: &str, code: &'static str) -> (String, At, &'static str) {
        (name.to_string(), At::File, code)
    }

    fn pins(files: &mut BTreeMap<String, String>, pins: &str) {
        files.insert(
            POLICY.to_string(),
            format!("[parser]\npins = {{ {pins} }}\n"),
        );
    }

    fn pin_problems(problems: &[Problem]) -> Vec<(String, At, &'static str)> {
        codes(problems)
            .into_iter()
            .filter(|(_, _, code)| *code == "pin_not_in_role")
            .collect()
    }

    #[test]
    fn a_pin_names_an_offering_of_its_role() {
        let mut files = good(&routes(VERIFY_BOTH, ""));
        pins(
            &mut files,
            "verify = \"agy.google_plan.gpro.none\", build = \"claude.claude_plan.opus.none\"",
        );
        let config = parse_control(&files).expect("each pin is an offering of its role");
        assert_eq!(config.policy.parser.pins.len(), 2);

        pins(
            &mut files,
            "build = \"agy.google_plan.gpro.none\", plan = \"claude.claude_plan.opus.none\", \
             chore = \"claude.claude_plan.opus.high\"",
        );
        let problems = parse_control(&files).unwrap_err();
        let at = |role: &str| At::Key(format!("parser.pins.{role}"));
        assert_eq!(
            codes(&problems),
            vec![
                (POLICY.to_string(), at("build"), "pin_not_in_role"),
                (POLICY.to_string(), at("chore"), "pin_not_in_role"),
            ]
        );
        assert!(matches!(
            &problems[0].kind,
            ProblemKind::PinNotInRole { offering } if offering == "agy.google_plan.gpro.none"
        ));

        // Routes or aliases with a problem leave the offerings unknown: no pin is checked.
        let mut broken = files.clone();
        broken.insert(
            ROUTES.to_string(),
            routes(VERIFY_BOTH, "[roles.bogus]\nofferings = []\n"),
        );
        let problems = parse_control(&broken).unwrap_err();
        assert!(!problems.is_empty());
        assert_eq!(pin_problems(&problems), vec![]);
        let mut broken = files.clone();
        broken.insert(
            ALIASES.to_string(),
            format!(
                "{ALIASES_OK}[harness.claude.\"a b\"]\nmodel = \"m\"\nvendor = \"anthropic\"\n"
            ),
        );
        let problems = parse_control(&broken).unwrap_err();
        assert!(problems.iter().any(|p| p.file == ALIASES));
        assert_eq!(pin_problems(&problems), vec![]);
        broken.remove(ALIASES);
        assert_eq!(pin_problems(&parse_control(&broken).unwrap_err()), vec![]);
    }

    #[test]
    fn a_good_bundle() {
        let text = routes(
            VERIFY_BOTH,
            "[roles.command]\nofferings = [{ harness = \"agy\", route = \"google_plan\", model = \"gpro\" }, \
             { harness = \"claude\", route = \"claude_plan\", model = \"opus\", effort = \"max\" }]\n",
        );
        let config = parse_control(&good(&text)).expect("a good bundle");
        let roles: Vec<&str> = config.routes.iter().map(|r| r.0).collect();
        assert_eq!(roles, ROLE_NAMES);
        assert_eq!(config.role("build")[0].id, "claude.claude_plan.opus.none");
        assert_eq!(config.role("verify").len(), 2);
        assert!(
            config.role("command").is_empty(),
            "a commander role is apart"
        );
        let commander: Vec<&str> = config.commander_routes.iter().map(|r| r.0).collect();
        assert_eq!(commander, ["command"]);
        let ids: Vec<String> = config.offerings().into_iter().map(|o| o.id).collect();
        assert_eq!(
            ids,
            [
                "claude.claude_plan.opus.none",
                "agy.google_plan.gpro.none",
                "claude.claude_plan.opus.high",
                "claude.claude_plan.opus.max",
            ]
        );
        let rubrics: Vec<&str> = config.rubrics.keys().map(String::as_str).collect();
        assert_eq!(rubrics, ["default", "strict"]);
        assert_eq!(
            config.rubric_version(DEFAULT_RUBRIC).as_deref(),
            Some("default@10e86c6514d4")
        );
        assert_eq!(config.rubric_version("gone"), None);
        assert_eq!(config.policy, Policy::default());
        assert!(config.hosts["mac"].enabled);
        assert_eq!(apply_problems(&config), vec![]);
    }

    #[test]
    fn missing_files_and_rubrics() {
        let problems = parse_control(&BTreeMap::new()).expect_err("an empty bundle");
        let mut want: Vec<_> = TOML_FILES.iter().map(|f| file(f, "file_missing")).collect();
        want.push(file("rubrics/default.md", "default_rubric_missing"));
        want.sort();
        assert_eq!(codes(&problems), want);
        let mut files = good(&routes(VERIFY_BOTH, ""));
        files.remove("rubrics/default.md");
        for name in [
            "rubrics/bad name.md",
            "rubrics/.md",
            "rubrics/a/b.md",
            "rubrics/default.MD",
        ] {
            files.insert(name.to_string(), String::new());
        }
        let problems = parse_control(&files).expect_err("no default rubric");
        assert_eq!(
            codes(&problems),
            vec![
                file("rubrics/.md", "bad_rubric_name"),
                file("rubrics/a/b.md", "bad_rubric_name"),
                file("rubrics/bad name.md", "bad_rubric_name"),
                file("rubrics/default.md", "default_rubric_missing"),
            ]
        );
    }

    #[test]
    fn a_missing_or_unreadable_file_is_one_problem() {
        // No aliases: the routes are read, the offerings are not resolved.
        let mut files = good(&routes(VERIFY_BOTH, ""));
        files.remove(ALIASES);
        let problems = parse_control(&files).expect_err("no aliases.toml");
        assert_eq!(codes(&problems), vec![file(ALIASES, "file_missing")]);
        // An unreadable routes.toml: no missing roles on top.
        let mut files = good("[x\n");
        files.insert(HOSTS.into(), "[hosts.v]\nkind = \"ssh_vm\"\n".into());
        let problems = parse_control(&files).expect_err("syntax");
        assert_eq!(
            codes(&problems),
            vec![
                (
                    HOSTS.into(),
                    At::Key("hosts.v.ssh_target".into()),
                    "ssh_target_missing"
                ),
                file(ROUTES, "toml_syntax"),
            ]
        );
    }

    #[test]
    fn an_equal_problem_comes_once() {
        // A quoted key and a table key name the same concurrency key: one problem, as in
        // the reference's `ControlError`.
        let mut files = good(&routes(VERIFY_BOTH, ""));
        files.insert(
            POLICY.into(),
            "\"ui.workers\" = 1\n[ui]\nworkers = 2\n".into(),
        );
        let problems = parse_control(&files).expect_err("a concurrency key");
        let one = (
            POLICY.to_string(),
            At::Key("ui.workers".into()),
            "concurrency_key",
        );
        assert_eq!(codes(&problems), vec![one.clone()]);
        // Two different keys stay two.
        files.insert(POLICY.into(), "[ui]\nworkers = 2\nslots = 3\n".into());
        let problems = parse_control(&files).expect_err("two concurrency keys");
        assert_eq!(
            codes(&problems),
            vec![
                (
                    POLICY.to_string(),
                    At::Key("ui.slots".into()),
                    "concurrency_key"
                ),
                one,
            ]
        );
    }

    #[test]
    fn every_file_is_scanned_for_secrets() {
        let token = format!("gh{}_{}", 'p', "a1".repeat(18));
        let mut files = good(&routes(VERIFY_BOTH, ""));
        files.insert("rubrics/default.md".into(), format!("judge\n{token}\n"));
        files.insert("notes/x.md".into(), token.clone());
        let problems = parse_control(&files).expect_err("secrets");
        assert_eq!(
            codes(&problems),
            vec![
                ("notes/x.md".into(), At::Line(1), "secret"),
                ("rubrics/default.md".into(), At::Line(2), "secret"),
            ]
        );
    }

    #[test]
    fn apply_problems_find_one_model_under_two_vendors_and_no_other_verifier() {
        let aliases = format!(
            "{ALIASES_OK}[harness.agy.copus]\nmodel = \"opus\"\nvendor = \"google\"\n\
             [harness.agy.spare]\nmodel = \"\"\nvendor = \"anthropic\"\n\
             [harness.claude.sonnet]\nmodel = \"claude-opus-5-5-20260101\"\nvendor = \"anthropic\"\n"
        );
        let verify = "{ harness = \"claude\", route = \"claude_plan\", model = \"sonnet\" }";
        let mut files = good(&routes(verify, ""));
        files.insert(ALIASES.into(), aliases);
        let config = parse_control(&files).expect("the schema takes it");
        // One model everywhere is the person's to accept, goal by goal; its false label is not.
        assert!(
            apply_problems(&config)
                .iter()
                .all(|p| matches!(p.kind, ProblemKind::SameModelOtherVendor { .. }))
        );
        // Here another model is in use, and it only does not judge.
        let commander = "[roles.command]\nofferings = [{ harness = \"agy\", \
             route = \"google_plan\", model = \"gpro\" }]\n";
        files.insert(ROUTES.into(), routes(verify, commander));
        let config = parse_control(&files).expect("the schema takes it");
        let problems = apply_problems(&config);
        let same = |at: &str, other: &str, models: [&str; 2], vendors: [&str; 2]| Problem {
            file: ALIASES.into(),
            at: At::Key(at.into()),
            kind: ProblemKind::SameModelOtherVendor {
                other: other.into(),
                models: models.map(String::from),
                vendors: vendors.map(String::from),
            },
        };
        let no_verifier = |role: &str| Problem {
            file: ROUTES.into(),
            at: At::Key(format!("roles.{role}")),
            kind: ProblemKind::NoCrossVerifier {
                offering: "claude.claude_plan.opus.none".into(),
                model: "claude-opus-5-5".into(),
            },
        };
        assert_eq!(
            problems,
            vec![
                // Key order: agy before claude, so the agy alias is the first of a pair.
                same(
                    "harness.agy.copus",
                    "harness.claude.opus",
                    ["opus", "claude-opus-5-5"],
                    ["google", "anthropic"]
                ),
                same(
                    "harness.agy.copus",
                    "harness.claude.sonnet",
                    ["opus", "claude-opus-5-5-20260101"],
                    ["google", "anthropic"]
                ),
                no_verifier("build"),
                no_verifier("test"),
                no_verifier("chore"),
            ]
        );
    }
}
