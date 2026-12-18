//! `aliases.toml` and `routes.toml` (DESIGN §4.1, §4.2; port of the v4 reference
//! `src/orch/control/schema.py`: `parse_aliases`, `parse_routes`, `resolve_offerings`).
//!
//! Code names no model id (§4.1). `routes.toml` lists, per role, the offerings a card of
//! that role may use: a harness, a route, a model alias and an effort. `aliases.toml` maps
//! each harness's alias to the model name the CLI takes and the vendor that made the model
//! (§4.2). [`resolve_offerings`] joins the two into [`Offering`]s.
//!
//! The readers report into the same [`Problem`] list as [`super::schema`], with its rules:
//! every problem at once, and a key that fixes a concurrency count left to [`read_toml`].
//! Within a table the entries come in key order, where the reference keeps the file's.
//!
//! Planned difference from the reference (PORT_DEFECTS.md P4b-18): a `nan` or an infinity
//! is [`read_toml`]'s problem, and a value holding one outside a table is passed over here.
//! The reference refused such a value too, as the wrong type, so the same files are refused
//! with another problem.
//!
//! Planned difference from the reference (DECISIONS_2026-12-09.md §4 item 2): Codex is on.
//! The reference turns the `codex` harness off; here it runs on the `codex_chatgpt`
//! subscription route (`openai:subscription`) with `openai` models, and its offerings name
//! an effort, one the Codex adapter takes, as the snapshot reader in `manager/applied.rs`
//! already reads them. The API routes stay refused, `openai_api` with them.
//!
//! [`read_toml`]: super::schema::read_toml

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use toml::{Table, Value};

use super::schema::{
    ALIASES, At, Problem, ProblemKind, ROUTES, Type, is_concurrency_key, push, typed, unknown_keys,
};
use crate::pystr::py_strip;
use crate::router::Offering;

/// The harnesses an offering may name.
pub const HARNESSES: [&str; 3] = ["claude", "agy", "codex"];
/// The vendors a model may come from (§4.2).
pub const VENDORS: [&str; 3] = ["anthropic", "google", "openai"];
/// Claude's and agy's effort levels from least to most (the reference's
/// `adapters/claude.py` `EFFORT_LEVELS` and `adapters/agy.py` `EFFORTS`).
pub const EFFORT_ORDER: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// Codex's effort levels from least to most, the ones its adapter passes on
/// (`orch-adapter-codex` `valid_options`).
pub const CODEX_EFFORTS: [&str; 6] = ["none", "minimal", "low", "medium", "high", "xhigh"];

/// The vendors an alias of `harness` may name. The Claude CLI serves Anthropic models only;
/// agy can also call Claude models (§4.2), so P1a-DEFAULT lets its aliases name either.
/// Codex runs OpenAI models.
#[must_use]
pub fn harness_vendors(harness: &str) -> &'static [&'static str] {
    match harness {
        "claude" => &["anthropic"],
        "agy" => &["google", "anthropic"],
        "codex" => &["openai"],
        _ => &[],
    }
}

/// The effort levels `harness` takes, from least to most.
#[must_use]
pub fn efforts(harness: &str) -> &'static [&'static str] {
    match harness {
        "claude" | "agy" => &EFFORT_ORDER,
        "codex" => &CODEX_EFFORTS,
        _ => &[],
    }
}

/// Whether an offering of `harness` must name its effort. Codex reads the user's own
/// defaults for what it is not told (DESIGN §1 item 2), so its worker config states the
/// effort (§7.2) and the adapter takes no offering without one.
#[must_use]
pub fn effort_required(harness: &str) -> bool {
    harness == "codex"
}

/// A route: its name, the harness it runs on and the limit bundle it draws from. The
/// subscription routes only.
pub const ROUTE_TABLE: [(&str, &str, &str); 3] = [
    ("claude_plan", "claude", "anthropic:subscription"),
    ("google_plan", "agy", "google:subscription"),
    ("codex_chatgpt", "codex", "openai:subscription"),
];
/// Pay-per-use API routes of the design, refused until P3 (§4.5, §14 P3).
pub const API_ROUTES: [&str; 3] = ["anthropic_api", "gemini_api", "openai_api"];
/// The routing roles every bundle names (the reference's `RoleName`, §4.1).
pub const ROLE_NAMES: [&str; 5] = ["plan", "test", "build", "verify", "chore"];
/// Commander roles (§16.8, §16.10): checked when present, unused in P1a.
pub const COMMANDER_ROLES: [&str; 3] = ["command", "command_lead", "command_idle"];

fn route(name: &str) -> Option<(&'static str, &'static str)> {
    ROUTE_TABLE.iter().find(|r| r.0 == name).map(|r| (r.1, r.2))
}

fn route_names() -> Vec<&'static str> {
    ROUTE_TABLE.iter().map(|r| r.0).collect()
}

/// The reference's `^[A-Za-z0-9_-]{1,64}$` under `re.match`: its `$` also matches before a
/// final newline, so one is allowed at the end. Alias and place names follow it.
pub(super) fn alias_name(name: &str) -> bool {
    let core = name.strip_suffix('\n').unwrap_or(name);
    (1..=64).contains(&core.len())
        && core
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Python's `str.isspace() or not str.isprintable()`. Python calls a character unprintable
/// when the Unicode database puts it in Other or Separator, but for the ASCII space, and every
/// character it calls white space is in one of those (a control or a separator), the ASCII
/// space too: so the characters of those categories, the ASCII space with them.
///
/// The categories come from the `regex` crate's Unicode tables, which may be of another
/// Unicode version than the Python that runs the reference: a character assigned in one
/// version and not the other is unassigned (`Cn`) in only one of them.
/// A model name the Codex launcher passes on (`orch-adapter-codex` `valid_options`): at most
/// 160 bytes of ASCII letters, digits and `._-/`.
fn codex_model(model: &str) -> bool {
    model.len() <= 160
        && model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
}

fn space_or_unprintable(c: char) -> bool {
    static OTHER_OR_SEPARATOR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[\p{Cc}\p{Cf}\p{Co}\p{Cn}\p{Zl}\p{Zp}\p{Zs}]$").expect("a fixed pattern")
    });
    OTHER_OR_SEPARATOR.is_match(c.encode_utf8(&mut [0; 4]))
}

/// One `aliases.toml` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alias {
    /// What the CLI gets, with Python's white space stripped; empty until the person fills
    /// it in.
    pub model: String,
    /// The model's vendor (`model_vendor`, §4.2).
    pub vendor: String,
}

/// `aliases.toml`: harness, then alias name.
pub type Aliases = BTreeMap<String, BTreeMap<String, Alias>>;

/// Whether `name` is a harness an offering may name, reporting it at `at` when not.
fn harness_name(file: &str, at: At, name: &str, problems: &mut Vec<Problem>) -> bool {
    if !HARNESSES.contains(&name) {
        push(
            problems,
            file,
            at,
            ProblemKind::UnknownHarness {
                got: name.to_string(),
            },
        );
        return false;
    }
    true
}

/// `aliases.toml` from its tree ([`read_toml`]): `[harness.<harness>.<alias>]` with
/// `model` and `vendor`. An entry with a problem is left out.
///
/// [`read_toml`]: super::schema::read_toml
#[must_use]
pub fn parse_aliases(doc: &Table, problems: &mut Vec<Problem>) -> Aliases {
    unknown_keys(ALIASES, "", doc, &["harness"], problems);
    let mut out = Aliases::new();
    let empty = Value::Table(Table::new());
    let root = doc.get("harness").unwrap_or(&empty);
    if !typed(
        ALIASES,
        At::Table("harness".into()),
        root,
        Type::Table,
        problems,
    ) {
        return out;
    }
    let Some(root) = root.as_table() else {
        return out;
    };
    for (harness, table) in root {
        let hpath = format!("harness.{harness}");
        if is_concurrency_key(harness)
            || !harness_name(ALIASES, At::Key(hpath.clone()), harness, problems)
        {
            continue;
        }
        if !typed(
            ALIASES,
            At::Table(hpath.clone()),
            table,
            Type::Table,
            problems,
        ) {
            continue;
        }
        let Some(table) = table.as_table() else {
            continue;
        };
        let per = out.entry(harness.clone()).or_default();
        for (name, entry) in table {
            let apath = format!("{hpath}.{name}");
            if is_concurrency_key(name) {
                continue;
            }
            if !alias_name(name) {
                push(
                    problems,
                    ALIASES,
                    At::Key(apath),
                    ProblemKind::BadAliasName { got: None },
                );
                continue;
            }
            if let Some(alias) = alias_entry(harness, &apath, entry, problems) {
                per.insert(name.clone(), alias);
            }
        }
    }
    out
}

fn alias_entry(
    harness: &str,
    apath: &str,
    entry: &Value,
    problems: &mut Vec<Problem>,
) -> Option<Alias> {
    if !typed(
        ALIASES,
        At::Table(apath.into()),
        entry,
        Type::Table,
        problems,
    ) {
        return None;
    }
    let entry = entry.as_table()?;
    unknown_keys(ALIASES, apath, entry, &["model", "vendor"], problems);
    let mut ok = true;
    for key in ["model", "vendor"] {
        let at = At::Key(format!("{apath}.{key}"));
        match entry.get(key) {
            None => {
                push(problems, ALIASES, at, ProblemKind::Missing);
                ok = false;
            }
            Some(v) => ok &= typed(ALIASES, at, v, Type::Str, problems),
        }
    }
    if !ok {
        return None;
    }
    let model = py_strip(entry.get("model")?.as_str()?);
    let vendor = entry.get("vendor")?.as_str()?;
    let allowed = harness_vendors(harness);
    if !allowed.contains(&vendor) {
        push(
            problems,
            ALIASES,
            At::Key(format!("{apath}.vendor")),
            ProblemKind::WrongVendor {
                harness: harness.to_string(),
                allowed,
                got: vendor.to_string(),
            },
        );
        return None;
    }
    if model.starts_with('-')
        || model.chars().any(space_or_unprintable)
        || (harness == "codex" && !codex_model(model))
    {
        push(
            problems,
            ALIASES,
            At::Key(format!("{apath}.model")),
            ProblemKind::BadModelName,
        );
        return None;
    }
    Some(Alias {
        model: model.to_string(),
        vendor: vendor.to_string(),
    })
}

/// One `offerings` item of `routes.toml`, before its alias is resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteEntry {
    pub role: String,
    /// Its place in the role's `offerings` list.
    pub index: usize,
    pub harness: String,
    pub route: String,
    pub model_alias: String,
    pub effort: Option<String>,
}

impl RouteEntry {
    /// Where the entry is in `routes.toml`.
    #[must_use]
    pub fn place(&self) -> String {
        format!("roles.{}.offerings[{}]", self.role, self.index)
    }

    #[must_use]
    pub fn offering_id(&self) -> String {
        Offering::make_id(
            &self.harness,
            &self.route,
            &self.model_alias,
            self.effort.as_deref(),
        )
    }
}

/// `routes.toml` from its tree ([`read_toml`]): the entries of each role, in role order
/// ([`ROLE_NAMES`], then [`COMMANDER_ROLES`]) and in file order within a role. Every role
/// of [`ROLE_NAMES`] must list at least one offering (P1a-DEFAULT: a missing role would
/// only fail later, at the first card of that kind). An entry with a problem is left out.
///
/// [`read_toml`]: super::schema::read_toml
#[must_use]
pub fn parse_routes(
    doc: &Table,
    problems: &mut Vec<Problem>,
) -> Vec<(&'static str, Vec<RouteEntry>)> {
    unknown_keys(ROUTES, "", doc, &["roles"], problems);
    let mut out = Vec::new();
    let empty = Value::Table(Table::new());
    let roles = doc.get("roles").unwrap_or(&empty);
    if !typed(
        ROUTES,
        At::Table("roles".into()),
        roles,
        Type::Table,
        problems,
    ) {
        return out;
    }
    let Some(roles) = roles.as_table() else {
        return out;
    };
    let allowed: Vec<&'static str> = ROLE_NAMES.iter().chain(&COMMANDER_ROLES).copied().collect();
    unknown_keys(ROUTES, "roles", roles, &allowed, problems);
    for role in allowed {
        let rpath = format!("roles.{role}");
        let Some(table) = roles.get(role) else {
            if ROLE_NAMES.contains(&role) {
                push(problems, ROUTES, At::Key(rpath), ProblemKind::MissingRole);
            }
            continue;
        };
        if let Some(entries) = role_entries(role, &rpath, table, problems) {
            out.push((role, entries));
        }
    }
    out
}

fn role_entries(
    role: &str,
    rpath: &str,
    table: &Value,
    problems: &mut Vec<Problem>,
) -> Option<Vec<RouteEntry>> {
    if !typed(
        ROUTES,
        At::Table(rpath.into()),
        table,
        Type::Table,
        problems,
    ) {
        return None;
    }
    let table = table.as_table()?;
    unknown_keys(ROUTES, rpath, table, &["offerings"], problems);
    let at = At::Key(format!("{rpath}.offerings"));
    let Some(items) = table.get("offerings") else {
        push(problems, ROUTES, at, ProblemKind::Missing);
        return None;
    };
    if !typed(ROUTES, at.clone(), items, Type::List, problems) {
        return None;
    }
    let items = items.as_array()?;
    if items.is_empty() {
        push(problems, ROUTES, at, ProblemKind::EmptyOfferings);
        return None;
    }
    let mut entries: Vec<RouteEntry> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let Some(entry) = route_entry(role, index, item, problems) else {
            continue;
        };
        let id = entry.offering_id();
        if entries.iter().any(|e| e.offering_id() == id) {
            push(
                problems,
                ROUTES,
                At::Key(entry.place()),
                ProblemKind::DuplicateOffering { id },
            );
            continue;
        }
        entries.push(entry);
    }
    Some(entries)
}

fn route_entry(
    role: &str,
    index: usize,
    item: &Value,
    problems: &mut Vec<Problem>,
) -> Option<RouteEntry> {
    let path = format!("roles.{role}.offerings[{index}]");
    let key = |k: &str| At::Key(format!("{path}.{k}"));
    if !typed(ROUTES, At::Key(path.clone()), item, Type::Table, problems) {
        return None;
    }
    let item = item.as_table()?;
    unknown_keys(
        ROUTES,
        &path,
        item,
        &["harness", "route", "model", "effort"],
        problems,
    );
    // The first missing key, then the first that is not text: the reference stops there.
    for k in ["harness", "route", "model"] {
        if !item.contains_key(k) {
            push(problems, ROUTES, key(k), ProblemKind::Missing);
            return None;
        }
    }
    for k in ["harness", "route", "model", "effort"] {
        if let Some(v) = item.get(k)
            && !typed(ROUTES, key(k), v, Type::Str, problems)
        {
            return None;
        }
    }
    let text = |k: &str| item.get(k).and_then(Value::as_str);
    let (harness, route_name, alias) = (text("harness")?, text("route")?, text("model")?);
    let effort = text("effort");
    if !harness_name(ROUTES, key("harness"), harness, problems) {
        return None;
    }
    if API_ROUTES.contains(&route_name) {
        push(
            problems,
            ROUTES,
            key("route"),
            ProblemKind::ApiRoute {
                route: route_name.to_string(),
                allowed: route_names(),
            },
        );
        return None;
    }
    let Some((route_harness, _)) = route(route_name) else {
        push(
            problems,
            ROUTES,
            key("route"),
            ProblemKind::UnknownRoute {
                got: route_name.to_string(),
                allowed: route_names(),
            },
        );
        return None;
    };
    if route_harness != harness {
        push(
            problems,
            ROUTES,
            key("route"),
            ProblemKind::RouteHarness {
                route: route_name.to_string(),
                harness: route_harness,
            },
        );
        return None;
    }
    if !alias_name(alias) {
        push(
            problems,
            ROUTES,
            key("model"),
            ProblemKind::BadAliasName {
                got: Some(alias.to_string()),
            },
        );
        return None;
    }
    if effort.is_none() && effort_required(harness) {
        push(
            problems,
            ROUTES,
            key("effort"),
            ProblemKind::EffortMissing {
                harness: harness.to_string(),
            },
        );
        return None;
    }
    if let Some(effort) = effort
        && !efforts(harness).contains(&effort)
    {
        push(
            problems,
            ROUTES,
            key("effort"),
            ProblemKind::UnknownEffort {
                harness: harness.to_string(),
                allowed: efforts(harness),
                got: effort.to_string(),
            },
        );
        return None;
    }
    Some(RouteEntry {
        role: role.to_string(),
        index,
        harness: harness.to_string(),
        route: route_name.to_string(),
        model_alias: alias.to_string(),
        effort: effort.map(str::to_string),
    })
}

/// The offerings of each role, through the alias table (§4.1, §4.2). An alias that is
/// missing or has no model yet is one problem, naming every entry that uses it; those
/// entries are left out.
#[must_use]
pub fn resolve_offerings(
    entries: &[(&'static str, Vec<RouteEntry>)],
    aliases: &Aliases,
    problems: &mut Vec<Problem>,
) -> Vec<(&'static str, Vec<Offering>)> {
    // (harness, alias) -> the entries that use it, in the order they come.
    let mut missing: Vec<((String, String), Vec<String>)> = Vec::new();
    let mut empty: Vec<((String, String), Vec<String>)> = Vec::new();
    let note = |list: &mut Vec<((String, String), Vec<String>)>, e: &RouteEntry| {
        let key = (e.harness.clone(), e.model_alias.clone());
        match list.iter_mut().find(|(k, _)| *k == key) {
            Some((_, uses)) => uses.push(e.place()),
            None => list.push((key, vec![e.place()])),
        }
    };
    let mut out = Vec::new();
    for (role, items) in entries {
        let mut resolved = Vec::new();
        for e in items {
            let Some(alias) = aliases.get(&e.harness).and_then(|a| a.get(&e.model_alias)) else {
                note(&mut missing, e);
                continue;
            };
            if alias.model.is_empty() {
                note(&mut empty, e);
                continue;
            }
            let limit_owner = route(&e.route).map_or("", |r| r.1);
            resolved.push(Offering {
                id: e.offering_id(),
                harness: e.harness.clone(),
                route: e.route.clone(),
                model_alias: e.model_alias.clone(),
                model: alias.model.clone(),
                effort: e.effort.clone(),
                model_vendor: alias.vendor.clone(),
                limit_owner: limit_owner.to_string(),
            });
        }
        out.push((*role, resolved));
    }
    for ((harness, alias), uses) in missing {
        push(
            problems,
            ALIASES,
            At::Table(format!("harness.{harness}.{alias}")),
            ProblemKind::AliasMissing { uses },
        );
    }
    for ((harness, alias), uses) in empty {
        push(
            problems,
            ALIASES,
            At::Key(format!("harness.{harness}.{alias}.model")),
            ProblemKind::AliasModelEmpty { harness, uses },
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::schema::read_toml;
    use super::*;

    fn tree(file: &str, text: &str, problems: &mut Vec<Problem>) -> Table {
        read_toml(file, text, problems).expect("TOML")
    }

    fn codes(problems: &[Problem]) -> Vec<(String, At, &'static str)> {
        let mut v: Vec<_> = problems
            .iter()
            .map(|p| (p.file.clone(), p.at.clone(), p.kind.code()))
            .collect();
        v.sort();
        v
    }

    fn key(file: &str, path: &str, code: &'static str) -> (String, At, &'static str) {
        (file.to_string(), At::Key(path.to_string()), code)
    }

    const ALIASES_OK: &str = "[harness.claude.opus]\nmodel = \" claude-opus-5-5 \"\nvendor = \"anthropic\"\n\
        [harness.agy.gpro]\nmodel = \"gemini-3-pro\"\nvendor = \"google\"\n\
        [harness.agy.copus]\nmodel = \"claude-opus-5-5\"\nvendor = \"anthropic\"\n";

    fn routes_ok(extra: &str) -> String {
        let mut text = String::new();
        for role in ROLE_NAMES {
            text.push_str(&format!(
                "[roles.{role}]\nofferings = [{{ harness = \"claude\", route = \"claude_plan\", model = \"opus\" }}, \
                 {{ harness = \"agy\", route = \"google_plan\", model = \"gpro\", effort = \"max\" }}]\n"
            ));
        }
        text + extra
    }

    #[test]
    fn a_good_bundle_resolves_in_role_and_file_order() {
        let mut problems = Vec::new();
        let aliases = parse_aliases(&tree(ALIASES, ALIASES_OK, &mut problems), &mut problems);
        let entries = parse_routes(&tree(ROUTES, &routes_ok(""), &mut problems), &mut problems);
        let resolved = resolve_offerings(&entries, &aliases, &mut problems);
        assert_eq!(problems, vec![]);
        assert_eq!(aliases["claude"]["opus"].model, "claude-opus-5-5");
        let roles: Vec<&str> = resolved.iter().map(|r| r.0).collect();
        assert_eq!(roles, ROLE_NAMES);
        let build = &resolved[2].1;
        assert_eq!(build.len(), 2);
        assert_eq!(
            build[1],
            Offering {
                id: "agy.google_plan.gpro.max".into(),
                harness: "agy".into(),
                route: "google_plan".into(),
                model_alias: "gpro".into(),
                model: "gemini-3-pro".into(),
                effort: Some("max".into()),
                model_vendor: "google".into(),
                limit_owner: "google:subscription".into(),
            }
        );
        assert_eq!(build[0].id, "claude.claude_plan.opus.none");
        assert_eq!(build[0].limit_owner, "anthropic:subscription");
    }

    #[test]
    fn alias_problems() {
        let mut problems = Vec::new();
        let text = "[harness.codex.x]\nmodel = \"m\"\nvendor = \"openai\"\n\
            [harness.gemini.x]\nmodel = \"m\"\nvendor = \"google\"\n\
            [harness.claude.\"bad name\"]\nmodel = \"m\"\nvendor = \"anthropic\"\n\
            [harness.claude.\"ok\\n\"]\nmodel = \"m\"\nvendor = \"anthropic\"\n\
            [harness.claude.g]\nmodel = \"gemini-3-pro\"\nvendor = \"google\"\n\
            [harness.claude.dash]\nmodel = \" -x\"\nvendor = \"anthropic\"\n\
            [harness.claude.zw]\nmodel = \"x\\u200by\"\nvendor = \"anthropic\"\n\
            [harness.claude.half]\nvendor = 1\nother = 2\n\
            [harness.claude.slots]\nmodel = \"m\"\n\
            [harness.agy]\nempty = { model = \"\", vendor = \"anthropic\" }\nnot_table = 3\n";
        let aliases = parse_aliases(&tree(ALIASES, text, &mut problems), &mut problems);
        let a = ALIASES;
        assert_eq!(codes(&problems), {
            let mut want = vec![
                key(a, "harness.gemini", "unknown_harness"),
                key(a, "harness.claude.bad name", "bad_alias_name"),
                key(a, "harness.claude.g.vendor", "wrong_vendor"),
                key(a, "harness.claude.dash.model", "bad_model_name"),
                key(a, "harness.claude.zw.model", "bad_model_name"),
                key(a, "harness.claude.half.model", "missing"),
                key(a, "harness.claude.half.vendor", "wrong_type"),
                key(a, "harness.claude.half.other", "unknown_key"),
                key(a, "harness.claude.slots", "concurrency_key"),
                (
                    a.to_string(),
                    At::Table("harness.agy.not_table".into()),
                    "wrong_type",
                ),
            ];
            want.sort();
            want
        });
        // The reference's `$` lets one final newline through.
        assert!(aliases["claude"].contains_key("ok\n"));
        assert_eq!(aliases["agy"]["empty"].model, "");
        assert_eq!(aliases["claude"].len(), 1);
        // Codex is on (DECISIONS_2026-12-09.md §4 item 2).
        assert_eq!(aliases["codex"]["x"].vendor, "openai");
    }

    #[test]
    fn codex_runs_on_its_subscription_route_with_a_named_effort() {
        let mut problems = Vec::new();
        let aliases = parse_aliases(
            &tree(
                ALIASES,
                &format!(
                    "{ALIASES_OK}[harness.codex.writer]\nmodel = \"gpt/4-test.v2\"\nvendor = \"openai\"\n\
                 [harness.codex.wrong]\nmodel = \"m\"\nvendor = \"anthropic\"\n\
                 [harness.claude.gpt]\nmodel = \"m\"\nvendor = \"openai\"\n\
                 [harness.codex.longest]\nmodel = \"{m160}\"\nvendor = \"openai\"\n\
                 [harness.codex.long]\nmodel = \"{m160}m\"\nvendor = \"openai\"\n\
                 [harness.codex.colon]\nmodel = \"gpt:bad\"\nvendor = \"openai\"\n\
                 [harness.codex.accent]\nmodel = \"gpt-\u{e9}\"\nvendor = \"openai\"\n\
                 [harness.claude.colon]\nmodel = \"claude:ok\"\nvendor = \"anthropic\"\n",
                    m160 = "m".repeat(160)
                ),
                &mut problems,
            ),
            &mut problems,
        );
        let codex = |route: &str, effort: &str| {
            format!("{{ harness = \"codex\", route = \"{route}\", model = \"writer\"{effort} }}")
        };
        let offerings = [
            codex("codex_chatgpt", ", effort = \"high\""),
            codex("codex_chatgpt", ", effort = \"none\""),
            codex("codex_chatgpt", ""),
            codex("codex_chatgpt", ", effort = \"max\""),
            codex("openai_api", ", effort = \"high\""),
            codex("claude_plan", ", effort = \"high\""),
            "{ harness = \"claude\", route = \"codex_chatgpt\", model = \"opus\" }".to_string(),
        ];
        let text = routes_ok("").replace(
            "[roles.test]\nofferings = [",
            &format!("[roles.test]\nofferings = [{}, ", offerings.join(", ")),
        );
        let entries = parse_routes(&tree(ROUTES, &text, &mut problems), &mut problems);
        let resolved = resolve_offerings(&entries, &aliases, &mut problems);
        let (a, r) = (ALIASES, ROUTES);
        let o = |i: usize, k: &str| format!("roles.test.offerings[{i}]{k}");
        // The Codex launcher's names only: no `:`, no non-ASCII and at most 160 bytes. The
        // other harnesses keep theirs.
        assert_eq!(aliases["codex"]["longest"].model.len(), 160);
        assert_eq!(aliases["claude"]["colon"].model, "claude:ok");
        let mut want = vec![
            key(a, "harness.codex.wrong.vendor", "wrong_vendor"),
            key(a, "harness.claude.gpt.vendor", "wrong_vendor"),
            key(a, "harness.codex.long.model", "bad_model_name"),
            key(a, "harness.codex.colon.model", "bad_model_name"),
            key(a, "harness.codex.accent.model", "bad_model_name"),
            key(r, &o(2, ".effort"), "effort_missing"),
            key(r, &o(3, ".effort"), "unknown_effort"),
            key(r, &o(4, ".route"), "api_route"),
            key(r, &o(5, ".route"), "route_harness"),
            key(r, &o(6, ".route"), "route_harness"),
        ];
        want.sort();
        assert_eq!(codes(&problems), want);
        let test = &resolved.iter().find(|r| r.0 == "test").expect("test").1;
        let ids: Vec<&str> = test.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "codex.codex_chatgpt.writer.high",
                "codex.codex_chatgpt.writer.none",
                "claude.claude_plan.opus.none",
                "agy.google_plan.gpro.max",
            ]
        );
        assert_eq!(test[0].limit_owner, "openai:subscription");
        assert_eq!(test[0].model_vendor, "openai");
        assert_eq!(test[0].model, "gpt/4-test.v2");
        assert!(problems.iter().any(|p| p.kind
            == ProblemKind::EffortMissing {
                harness: "codex".into()
            }));
    }

    #[test]
    fn route_problems() {
        let mut problems = Vec::new();
        let text = routes_ok(
            "[roles.command]\nofferings = [\n\
               { harness = \"claude\", route = \"anthropic_api\", model = \"opus\" },\n\
               { harness = \"claude\", route = \"x_plan\", model = \"opus\" },\n\
               { harness = \"claude\", route = \"google_plan\", model = \"opus\" },\n\
               { harness = \"claude\", route = \"claude_plan\", model = \"bad name\" },\n\
               { harness = \"claude\", route = \"claude_plan\", model = \"opus\", effort = \"ultra\" },\n\
               { harness = \"claude\", route = \"claude_plan\", model = \"opus\" },\n\
               { harness = \"claude\", route = \"claude_plan\", model = \"opus\" },\n\
               { harness = \"codex\", route = \"claude_plan\" },\n\
               { harness = 1, route = 2, model = \"opus\" },\n\
               { route = \"claude_plan\", model = \"opus\" },\n\
               3,\n\
             ]\n\
             [roles.command_lead]\noffers = 1\n\
             [roles.command_idle]\nofferings = []\n\
             [roles.review]\nofferings = 1\n",
        )
        .replace("[roles.chore]", "[roles.x]");
        let entries = parse_routes(&tree(ROUTES, &text, &mut problems), &mut problems);
        let r = ROUTES;
        let o = |i: usize, k: &str| format!("roles.command.offerings[{i}]{k}");
        let mut want = vec![
            key(r, "roles.x", "unknown_key"),
            key(r, "roles.review", "unknown_key"),
            key(r, "roles.chore", "missing_role"),
            key(r, &o(0, ".route"), "api_route"),
            key(r, &o(1, ".route"), "unknown_route"),
            key(r, &o(2, ".route"), "route_harness"),
            key(r, &o(3, ".model"), "bad_alias_name"),
            key(r, &o(4, ".effort"), "unknown_effort"),
            key(r, &o(6, ""), "duplicate_offering"),
            key(r, &o(7, ".model"), "missing"),
            key(r, &o(8, ".harness"), "wrong_type"),
            key(r, &o(9, ".harness"), "missing"),
            key(r, &o(10, ""), "wrong_type"),
            key(r, "roles.command_lead.offers", "unknown_key"),
            key(r, "roles.command_lead.offerings", "missing"),
            key(r, "roles.command_idle.offerings", "empty_offerings"),
        ];
        want.sort();
        assert_eq!(codes(&problems), want);
        let command = entries.iter().find(|e| e.0 == "command").expect("command");
        assert_eq!(command.1.len(), 1);
        assert_eq!(command.1[0].index, 5);
        assert!(
            !entries
                .iter()
                .any(|e| e.0 == "chore" || e.0 == "command_idle")
        );
    }

    #[test]
    fn missing_and_empty_aliases_name_every_use() {
        let mut problems = Vec::new();
        let aliases = parse_aliases(
            &tree(
                ALIASES,
                "[harness.claude.opus]\nmodel = \"\"\nvendor = \"anthropic\"\n",
                &mut problems,
            ),
            &mut problems,
        );
        let routes = routes_ok("").replace("model = \"gpro\", ", "model = \"gone\", ");
        let entries = parse_routes(&tree(ROUTES, &routes, &mut problems), &mut problems);
        let resolved = resolve_offerings(&entries, &aliases, &mut problems);
        assert!(resolved.iter().all(|(_, items)| items.is_empty()));
        let uses = |i: usize| -> Vec<String> {
            ROLE_NAMES
                .iter()
                .map(|r| format!("roles.{r}.offerings[{i}]"))
                .collect()
        };
        assert_eq!(
            problems,
            vec![
                Problem {
                    file: ALIASES.into(),
                    at: At::Table("harness.agy.gone".into()),
                    kind: ProblemKind::AliasMissing { uses: uses(1) },
                },
                Problem {
                    file: ALIASES.into(),
                    at: At::Key("harness.claude.opus.model".into()),
                    kind: ProblemKind::AliasModelEmpty {
                        harness: "claude".into(),
                        uses: uses(0),
                    },
                },
            ]
        );
    }

    #[test]
    fn missing_files_parts_and_wrong_roots() {
        let mut problems = Vec::new();
        let entries = parse_routes(&Table::new(), &mut problems);
        let aliases = parse_aliases(&Table::new(), &mut problems);
        assert!(entries.is_empty() && aliases.is_empty());
        let mut want: Vec<_> = ROLE_NAMES
            .iter()
            .map(|r| key(ROUTES, &format!("roles.{r}"), "missing_role"))
            .collect();
        want.sort();
        assert_eq!(codes(&problems), want);
        let mut problems = Vec::new();
        let _ = parse_routes(&tree(ROUTES, "roles = 1\n", &mut problems), &mut problems);
        let _ = parse_aliases(
            &tree(ALIASES, "harness = []\nx = 1\n", &mut problems),
            &mut problems,
        );
        assert_eq!(
            codes(&problems),
            vec![
                (ALIASES.into(), At::Table("harness".into()), "wrong_type"),
                key(ALIASES, "x", "unknown_key"),
                (ROUTES.into(), At::Table("roles".into()), "wrong_type"),
            ]
        );
    }

    #[test]
    fn names_and_printable_text() {
        for name in ["a", "A-_9", "ok\n", &"x".repeat(64)] {
            assert!(alias_name(name), "{name:?}");
        }
        for name in ["", "a b", "ok\n\n", "\nok", &"x".repeat(65), "é", "a.b"] {
            assert!(!alias_name(name), "{name:?}");
        }
        // Every character Python calls white space (`str.isspace`) is refused. The ASCII
        // space is printable but white space, so it is refused too.
        for c in ('\0'..=char::MAX).filter(|&c| crate::pystr::py_space(c)) {
            assert!(space_or_unprintable(c), "{c:?}");
        }
        for c in [
            ' ', '\u{200b}', '\u{3000}', '\x1c', '\t', '\u{a0}', '\u{2028}', '\u{e000}', '\u{378}',
        ] {
            assert!(space_or_unprintable(c), "{c:?}");
        }
        for c in ['a', '\u{AC00}', 'é', '-', '\u{301}'] {
            assert!(!space_or_unprintable(c), "{c:?}");
        }
    }
}
