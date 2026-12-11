//! The dependency-direction check (docs/RUST_ARCHITECTURE.md §5, DESIGN.md §29 boundary test 1).
//!
//! Every workspace member must be a crate of that document's table, every dependency between
//! orch crates must be an edge of its graph, and the five prohibition rules must hold. Rules
//! about a crate that does not exist yet (`orch-tui`, `orch-adapter-codex`) have nothing to
//! look at and so apply as soon as the crate is created.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde_json::Value;

/// The crates of docs/RUST_ARCHITECTURE.md §2 and §3. A crate missing here fails the check:
/// a new crate changes that document first, then this list.
pub const KNOWN: &[&str] = &[
    "orch",
    "orch-adapter-agy",
    "orch-adapter-claude",
    "orch-adapter-codex",
    "orch-client",
    "orch-contract",
    "orch-engine",
    "orch-harness",
    "orch-mergeq",
    "orch-mergeq-model",
    "orch-mock",
    "orch-store",
    "orch-tui",
    "xtask",
];

/// The graph of §5: (from, to). Any dependency kind may use these edges.
const EDGES: &[(&str, &str)] = &[
    ("orch", "orch-tui"),
    ("orch", "orch-client"),
    ("orch", "orch-engine"),
    ("orch", "orch-adapter-claude"),
    ("orch", "orch-adapter-agy"),
    ("orch", "orch-adapter-codex"),
    ("orch-tui", "orch-client"),
    ("orch-tui", "orch-contract"),
    ("orch-client", "orch-contract"),
    ("orch-client", "orch-store"),
    ("orch-engine", "orch-contract"),
    ("orch-engine", "orch-store"),
    ("orch-engine", "orch-mergeq"),
    ("orch-engine", "orch-harness"),
    ("orch-adapter-claude", "orch-harness"),
    ("orch-adapter-agy", "orch-harness"),
    ("orch-adapter-codex", "orch-harness"),
    ("orch-mock", "orch-client"),
    ("orch-mock", "orch-contract"),
    ("orch-mergeq-model", "orch-mergeq"),
    // Rule 2: xtask is the one crate that turns on orch-contract's `schema` feature.
    ("xtask", "orch-contract"),
];

/// Edges of §5 allowed only as a dev-dependency (rule 1: the TUI tests against the Mock).
const DEV_EDGES: &[(&str, &str)] = &[("orch-tui", "orch-mock")];

/// Rule 2: the external crates orch-contract may use.
const CONTRACT_EXTERNAL: &[&str] = &["serde", "serde_json"];
const SCHEMA_FEATURE: &str = "schema";
const SCHEMARS: &str = "schemars";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Normal,
    Dev,
    Build,
}

#[derive(Clone, Debug)]
pub struct Dep {
    /// The package name (not a rename).
    pub name: String,
    pub kind: Kind,
    pub optional: bool,
    /// Features of the dependency this crate turns on.
    pub features: Vec<String>,
    /// An orch crate or xtask (a workspace member, a crate of the §2/§3 table or any `orch-*`
    /// package), as opposed to an external crate, wherever it comes from.
    pub internal: bool,
    /// Comes from this workspace by `path` (not from a registry or git).
    pub local: bool,
    /// The key the dependency has in this crate's manifest when renamed
    /// (`key = { package = "..." }`); feature entries name it as `<key>/<feature>`.
    pub rename: Option<String>,
}

impl Dep {
    /// The name this crate's feature table uses for the dependency.
    pub fn key(&self) -> &str {
        self.rename.as_deref().unwrap_or(&self.name)
    }
}

#[derive(Clone, Debug)]
pub struct Crate {
    pub name: String,
    pub deps: Vec<Dep>,
    /// The crate's own `[features]` table.
    pub features: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Debug, Default)]
pub struct Workspace {
    pub crates: Vec<Crate>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    /// A workspace member that is not in the §2/§3 table.
    UnknownCrate,
    /// A dependency between orch crates that is not an edge of the §5 graph.
    Graph,
    /// §5 prohibition rules 1 to 5.
    Prohibition(u8),
    /// An orch crate taken from a registry or git instead of this workspace: the graph and the
    /// rules only see path dependencies, so such a dependency would slip past them.
    NotLocal,
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Rule::UnknownCrate => write!(f, "unknown crate"),
            Rule::Graph => write!(f, "graph"),
            Rule::Prohibition(n) => write!(f, "rule {n}"),
            Rule::NotLocal => write!(f, "not local"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Violation {
    pub rule: Rule,
    pub message: String,
}

fn kind_name(k: Kind) -> &'static str {
    match k {
        Kind::Normal => "dependency",
        Kind::Dev => "dev-dependency",
        Kind::Build => "build-dependency",
    }
}

/// Reads `cargo metadata --format-version 1` output into the workspace members and the
/// dependencies they declare.
pub fn parse_metadata(json: &[u8]) -> Result<Workspace, String> {
    let v: Value = serde_json::from_slice(json).map_err(|e| e.to_string())?;
    let members: BTreeSet<&str> = v["workspace_members"]
        .as_array()
        .ok_or("no workspace_members")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let packages = v["packages"].as_array().ok_or("no packages")?;
    let mut raw = Vec::new();
    for p in packages {
        let id = p["id"].as_str().ok_or("package without id")?;
        if members.contains(id) {
            raw.push(p);
        }
    }
    let names: BTreeSet<&str> = raw.iter().filter_map(|p| p["name"].as_str()).collect();
    let mut crates = Vec::new();
    for p in raw {
        let name = p["name"]
            .as_str()
            .ok_or("package without name")?
            .to_string();
        let mut deps = Vec::new();
        for d in p["dependencies"]
            .as_array()
            .ok_or("package without dependencies")?
        {
            let dep_name = d["name"].as_str().ok_or("dependency without name")?;
            let kind = match d["kind"].as_str() {
                None => Kind::Normal,
                Some("dev") => Kind::Dev,
                Some("build") => Kind::Build,
                Some(other) => return Err(format!("{name}: unknown dependency kind {other:?}")),
            };
            deps.push(Dep {
                name: dep_name.to_string(),
                kind,
                optional: d["optional"].as_bool().unwrap_or(false),
                features: strings(&d["features"]),
                internal: names.contains(dep_name)
                    || KNOWN.contains(&dep_name)
                    || dep_name.starts_with("orch-"),
                local: !d["path"].is_null(),
                rename: d["rename"].as_str().map(str::to_string),
            });
        }
        let features = p["features"]
            .as_object()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), strings(v))).collect())
            .unwrap_or_default();
        crates.push(Crate {
            name,
            deps,
            features,
        });
    }
    Ok(Workspace { crates })
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Every violation of §5 in the workspace, in a stable order.
pub fn check(ws: &Workspace) -> Vec<Violation> {
    let mut out = Vec::new();
    // orch-contract's features that turn `schema` or schemars on, directly or through other
    // features.
    let schema_features: BTreeSet<String> = ws
        .crates
        .iter()
        .find(|c| c.name == "orch-contract")
        .map(|c| {
            c.features
                .keys()
                .filter(|f| {
                    let reached = closure(c, f);
                    reached.contains(SCHEMA_FEATURE) || pulls_schemars(c, &reached)
                })
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
        .into_iter()
        .chain([SCHEMA_FEATURE.to_string()])
        .collect();
    let mut bad = |rule: Rule, message: String| out.push(Violation { rule, message });

    for c in &ws.crates {
        let from = c.name.as_str();
        if !KNOWN.contains(&from) {
            bad(
                Rule::UnknownCrate,
                format!(
                    "{from} is not a crate of docs/RUST_ARCHITECTURE.md §2/§3; add it to that \
                     document (and to xtask's list) first"
                ),
            );
        }
        for d in &c.deps {
            let to = d.name.as_str();
            let what = kind_name(d.kind);
            if d.internal && !d.local {
                bad(
                    Rule::NotLocal,
                    format!(
                        "{from} -> {to} ({what}) does not come from this workspace by path; an \
                         orch crate is used only from here"
                    ),
                );
            }
            if d.internal {
                let edge = EDGES.contains(&(from, to));
                let dev_edge = d.kind == Kind::Dev && DEV_EDGES.contains(&(from, to));
                if !edge && !dev_edge {
                    bad(
                        Rule::Graph,
                        format!("{from} -> {to} ({what}) is not an edge of the §5 graph"),
                    );
                }
            }

            // Rule 1: orch-tui depends only on orch-contract and orch-client (orch-mock as a
            // dev-dependency only).
            if from == "orch-tui" && d.internal {
                let ok = matches!(to, "orch-contract" | "orch-client")
                    || (to == "orch-mock" && d.kind == Kind::Dev);
                if !ok {
                    bad(
                        Rule::Prohibition(1),
                        format!(
                            "orch-tui -> {to} ({what}): the TUI uses only orch-contract and \
                             orch-client (orch-mock only as a dev-dependency)"
                        ),
                    );
                }
            }

            // Rule 2: orch-contract depends on no orch crate; externally only serde and
            // serde_json, plus schemars behind the `schema` feature.
            if from == "orch-contract" {
                if d.internal {
                    bad(
                        Rule::Prohibition(2),
                        format!(
                            "orch-contract -> {to} ({what}): the contract depends on no orch crate"
                        ),
                    );
                } else if to == SCHEMARS {
                    if !d.optional || d.kind != Kind::Normal {
                        bad(
                            Rule::Prohibition(2),
                            format!(
                                "orch-contract -> schemars ({what}) must be an optional \
                                 dependency, turned on only by the `schema` feature"
                            ),
                        );
                    }
                } else if !CONTRACT_EXTERNAL.contains(&to) {
                    bad(
                        Rule::Prohibition(2),
                        format!(
                            "orch-contract -> {to} ({what}): the contract's external crates are \
                             serde and serde_json only (schemars behind `schema`)"
                        ),
                    );
                }
            }

            // The `schema` feature of orch-contract is xtask's alone, also through another
            // contract feature that turns it on.
            if to == "orch-contract" && from != "xtask" {
                for f in d.features.iter().filter(|f| schema_features.contains(*f)) {
                    bad(
                        Rule::Prohibition(2),
                        format!(
                            "{from} turns on orch-contract's `{f}` feature, which turns on \
                             `schema`; only xtask may"
                        ),
                    );
                }
            }

            // Rule 3: orch-mergeq uses the standard library only.
            if from == "orch-mergeq" {
                bad(
                    Rule::Prohibition(3),
                    format!(
                        "orch-mergeq -> {to} ({what}): the merge-queue state machine is std only"
                    ),
                );
            }

            // Rule 4: adapters never depend on the engine or the store.
            if from.starts_with("orch-adapter-") && matches!(to, "orch-engine" | "orch-store") {
                bad(
                    Rule::Prohibition(4),
                    format!(
                        "{from} -> {to} ({what}): an adapter depends on neither the engine nor the store"
                    ),
                );
            }

            // Rule 5: the engine never depends on the TUI.
            if from == "orch-engine" && to == "orch-tui" {
                bad(
                    Rule::Prohibition(5),
                    format!(
                        "orch-engine -> orch-tui ({what}): the engine does not depend on the TUI"
                    ),
                );
            }
        }

        // Features that reach orch-contract's `schema` from another crate, under the key the
        // dependency has there (a rename included).
        if from != "xtask" {
            let keys: BTreeSet<&str> = c
                .deps
                .iter()
                .filter(|d| d.name == "orch-contract")
                .map(Dep::key)
                .collect();
            for (feat, list) in &c.features {
                let turns_on_schema = list.iter().any(|x| {
                    let Some((key, f)) = x.split_once('/') else {
                        return false;
                    };
                    let key = key.strip_suffix('?').unwrap_or(key);
                    keys.contains(key) && schema_features.contains(f)
                });
                if turns_on_schema {
                    bad(
                        Rule::Prohibition(2),
                        format!(
                            "{from}'s feature `{feat}` turns on orch-contract's `schema` \
                             feature; only xtask may"
                        ),
                    );
                }
            }
        }

        // Rule 2: schemars comes in only through `schema`. No other feature, `default`
        // included, turns on schemars or `schema`, directly or through other features.
        if from == "orch-contract" {
            for feat in c.features.keys().filter(|f| *f != SCHEMA_FEATURE) {
                let reached = closure(c, feat);
                if reached.contains(SCHEMA_FEATURE) || pulls_schemars(c, &reached) {
                    bad(
                        Rule::Prohibition(2),
                        format!(
                            "orch-contract's feature `{feat}` turns on `schema` or schemars; \
                             only `schema` may, and only xtask turns it on"
                        ),
                    );
                }
            }
        }
    }
    out
}

/// Whether the feature entries `reached` of `c` turn schemars on, under the key schemars has
/// in `c`'s manifest (a rename included): `key`, `dep:key`, `key/f` or `key?/f`.
fn pulls_schemars(c: &Crate, reached: &BTreeSet<&str>) -> bool {
    let keys: BTreeSet<&str> = c
        .deps
        .iter()
        .filter(|d| d.name == SCHEMARS)
        .map(Dep::key)
        .chain([SCHEMARS])
        .collect();
    reached.iter().any(|x| {
        let x = x.strip_prefix("dep:").unwrap_or(x);
        let key = x.split_once('/').map_or(x, |(k, _)| k);
        keys.contains(key.strip_suffix('?').unwrap_or(key))
    })
}

/// Everything the feature `start` of `c` turns on, transitively: its own features and the
/// entries they list (`dep:x`, `x/f` included). `start` itself is in the set.
fn closure<'a>(c: &'a Crate, start: &'a str) -> BTreeSet<&'a str> {
    let mut seen = BTreeSet::new();
    let mut todo = vec![start];
    while let Some(f) = todo.pop() {
        if !seen.insert(f) {
            continue;
        }
        if let Some(list) = c.features.get(f) {
            todo.extend(list.iter().map(String::as_str));
        }
    }
    seen
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dep(name: &str, kind: Kind) -> Dep {
        Dep {
            name: name.into(),
            kind,
            optional: false,
            features: vec![],
            internal: name == "xtask" || name.starts_with("orch"),
            local: true,
            rename: None,
        }
    }

    fn krate(name: &str, deps: Vec<Dep>) -> Crate {
        Crate {
            name: name.into(),
            deps,
            features: BTreeMap::new(),
        }
    }

    fn find<'a>(ws: &'a mut Workspace, name: &str) -> &'a mut Crate {
        ws.crates.iter_mut().find(|c| c.name == name).unwrap()
    }

    /// Every crate of §2 with every edge of §5, the contract's allowed externals and the
    /// `schema` feature as §5 rule 2 describes it.
    fn full_design() -> Workspace {
        let mut crates: Vec<Crate> = KNOWN.iter().map(|n| krate(n, vec![])).collect();
        let mut ws = Workspace { crates: Vec::new() };
        for (from, to) in EDGES {
            let c = crates.iter_mut().find(|c| c.name == *from).unwrap();
            let mut d = dep(to, Kind::Normal);
            if (*from, *to) == ("xtask", "orch-contract") {
                d.features = vec![SCHEMA_FEATURE.into()];
            }
            c.deps.push(d);
        }
        for (from, to) in DEV_EDGES {
            let c = crates.iter_mut().find(|c| c.name == *from).unwrap();
            c.deps.push(dep(to, Kind::Dev));
        }
        let contract = crates
            .iter_mut()
            .find(|c| c.name == "orch-contract")
            .unwrap();
        contract.deps.push(dep("serde", Kind::Normal));
        contract.deps.push(dep("serde_json", Kind::Normal));
        contract.deps.push(dep("serde_json", Kind::Dev));
        contract.deps.push(Dep {
            optional: true,
            ..dep(SCHEMARS, Kind::Normal)
        });
        contract
            .features
            .insert(SCHEMA_FEATURE.into(), vec!["dep:schemars".into()]);
        contract.features.insert("default".into(), vec![]);
        let x = crates.iter_mut().find(|c| c.name == "xtask").unwrap();
        x.deps.push(dep("serde_json", Kind::Normal));
        ws.crates = crates;
        ws
    }

    fn rules(ws: &Workspace) -> Vec<Rule> {
        check(ws).into_iter().map(|v| v.rule).collect()
    }

    /// The check fails on `ws` and names `rule` among its reasons.
    #[track_caller]
    fn caught(ws: &Workspace, rule: Rule) {
        let found = rules(ws);
        assert!(
            found.contains(&rule),
            "expected {rule}, got {:?}",
            check(ws)
        );
    }

    #[test]
    fn the_whole_design_passes() {
        let v = check(&full_design());
        assert!(v.is_empty(), "{v:?}");
    }

    #[test]
    fn crates_that_do_not_exist_yet_skip_their_rules() {
        let mut ws = full_design();
        ws.crates
            .retain(|c| c.name != "orch-tui" && c.name != "orch-adapter-codex");
        for c in &mut ws.crates {
            c.deps
                .retain(|d| d.name != "orch-tui" && d.name != "orch-adapter-codex");
        }
        assert!(check(&ws).is_empty());
    }

    #[test]
    fn an_unknown_orch_crate_fails() {
        let mut ws = full_design();
        ws.crates.push(krate("orch-commander", vec![]));
        caught(&ws, Rule::UnknownCrate);
    }

    #[test]
    fn an_edge_outside_the_graph_fails() {
        let mut ws = full_design();
        find(&mut ws, "orch-store")
            .deps
            .push(dep("orch-contract", Kind::Normal));
        assert_eq!(rules(&ws), vec![Rule::Graph]);
        // A dev-dependency is an edge too.
        let mut ws = full_design();
        find(&mut ws, "orch-engine")
            .deps
            .push(dep("orch-mock", Kind::Dev));
        assert_eq!(rules(&ws), vec![Rule::Graph]);
    }

    #[test]
    fn rule_1_tui_uses_only_contract_and_client() {
        for (to, kind) in [
            ("orch-engine", Kind::Normal),
            ("orch-store", Kind::Normal),
            ("orch-adapter-claude", Kind::Dev),
            ("orch-mock", Kind::Normal),
            ("orch-mock", Kind::Build),
        ] {
            let mut ws = full_design();
            find(&mut ws, "orch-tui").deps.push(dep(to, kind));
            caught(&ws, Rule::Prohibition(1));
        }
    }

    #[test]
    fn rule_2_contract_depends_on_no_orch_crate_and_only_on_serde() {
        let mut ws = full_design();
        find(&mut ws, "orch-contract")
            .deps
            .push(dep("orch-store", Kind::Normal));
        caught(&ws, Rule::Prohibition(2));

        for external in ["tokio", "rusqlite"] {
            let mut ws = full_design();
            find(&mut ws, "orch-contract")
                .deps
                .push(dep(external, Kind::Normal));
            assert_eq!(rules(&ws), vec![Rule::Prohibition(2)], "{external}");
        }
    }

    #[test]
    fn rule_2_schemars_only_behind_the_schema_feature_and_only_for_xtask() {
        // schemars as a plain dependency.
        let mut ws = full_design();
        let c = find(&mut ws, "orch-contract");
        c.deps.retain(|d| d.name != SCHEMARS);
        c.deps.push(dep(SCHEMARS, Kind::Normal));
        caught(&ws, Rule::Prohibition(2));

        // `schema` on by default.
        let mut ws = full_design();
        find(&mut ws, "orch-contract")
            .features
            .insert("default".into(), vec![SCHEMA_FEATURE.into()]);
        caught(&ws, Rule::Prohibition(2));

        // Another feature turns schemars on.
        let mut ws = full_design();
        find(&mut ws, "orch-contract")
            .features
            .insert("docs".into(), vec!["dep:schemars".into()]);
        caught(&ws, Rule::Prohibition(2));

        // A crate other than xtask turns `schema` on, in its dependency or in a feature.
        let mut ws = full_design();
        let e = find(&mut ws, "orch-engine");
        e.deps
            .iter_mut()
            .find(|d| d.name == "orch-contract")
            .unwrap()
            .features
            .push(SCHEMA_FEATURE.into());
        caught(&ws, Rule::Prohibition(2));
        let mut ws = full_design();
        find(&mut ws, "orch-mock")
            .features
            .insert("schemas".into(), vec!["orch-contract/schema".into()]);
        caught(&ws, Rule::Prohibition(2));
    }

    #[test]
    fn rule_2_renamed_schemars_inside_the_contract() {
        // orch-contract declares schemars under another key: `schema` may still turn it on.
        let renamed = || {
            let mut ws = full_design();
            let c = find(&mut ws, "orch-contract");
            c.deps
                .iter_mut()
                .find(|d| d.name == SCHEMARS)
                .unwrap()
                .rename = Some("s".into());
            c.features
                .insert(SCHEMA_FEATURE.into(), vec!["dep:s".into()]);
            ws
        };
        assert!(check(&renamed()).is_empty(), "{:?}", check(&renamed()));

        // Any other feature that reaches it under the new key is caught: `dep:s`, `s/...`,
        // `s?/...`, and the implicit feature `s`.
        for (feat, entry) in [
            ("default", "dep:s"),
            ("other", "s/derive"),
            ("other", "s?/derive"),
            ("s", "dep:s"),
        ] {
            let mut ws = renamed();
            find(&mut ws, "orch-contract")
                .features
                .insert(feat.into(), vec![entry.into()]);
            caught(&ws, Rule::Prohibition(2));
        }

        // A crate other than xtask that turns on such a feature is caught too.
        let mut ws = renamed();
        find(&mut ws, "orch-contract")
            .features
            .insert("other".into(), vec!["s/derive".into()]);
        find(&mut ws, "orch-engine")
            .deps
            .iter_mut()
            .find(|d| d.name == "orch-contract")
            .unwrap()
            .features
            .push("other".into());
        let found = check(&ws);
        assert!(
            found
                .iter()
                .any(|v| v.rule == Rule::Prohibition(2) && v.message.starts_with("orch-engine")),
            "{found:?}"
        );
    }

    #[test]
    fn rule_2_schema_through_another_contract_feature_or_a_renamed_dependency() {
        // A contract feature that turns on `schema` is itself caught, and so is a crate other
        // than xtask that turns that feature on.
        let mut ws = full_design();
        find(&mut ws, "orch-contract")
            .features
            .insert("extra".into(), vec![SCHEMA_FEATURE.into()]);
        caught(&ws, Rule::Prohibition(2));
        find(&mut ws, "orch-engine")
            .deps
            .iter_mut()
            .find(|d| d.name == "orch-contract")
            .unwrap()
            .features
            .push("extra".into());
        let engine = check(&ws)
            .into_iter()
            .filter(|v| v.rule == Rule::Prohibition(2) && v.message.starts_with("orch-engine"))
            .count();
        assert_eq!(engine, 1, "{:?}", check(&ws));

        // Two steps away: `outer` turns on `extra`, which turns on `schema`.
        let mut ws = full_design();
        let c = find(&mut ws, "orch-contract");
        c.features
            .insert("extra".into(), vec![SCHEMA_FEATURE.into()]);
        c.features.insert("outer".into(), vec!["extra".into()]);
        let found = check(&ws);
        assert!(
            found.iter().any(|v| v.message.contains("`outer`")),
            "{found:?}"
        );

        // orch-contract renamed in orch-engine's manifest, `schema` turned on under the new key.
        let mut ws = full_design();
        let e = find(&mut ws, "orch-engine");
        e.deps
            .iter_mut()
            .find(|d| d.name == "orch-contract")
            .unwrap()
            .rename = Some("c".into());
        e.features.insert("sneaky".into(), vec!["c?/schema".into()]);
        caught(&ws, Rule::Prohibition(2));

        // A contract feature that reaches neither `schema` nor schemars is allowed anywhere.
        let mut ws = full_design();
        find(&mut ws, "orch-contract")
            .features
            .insert("plain".into(), vec![]);
        let e = find(&mut ws, "orch-engine");
        e.deps
            .iter_mut()
            .find(|d| d.name == "orch-contract")
            .unwrap()
            .features
            .push("plain".into());
        e.features
            .insert("p".into(), vec!["orch-contract/plain".into()]);
        assert!(check(&ws).is_empty(), "{:?}", check(&ws));
    }

    #[test]
    fn rule_3_mergeq_is_std_only() {
        for (to, kind) in [
            ("serde_json", Kind::Normal),
            ("proptest", Kind::Dev),
            ("cc", Kind::Build),
            ("orch-contract", Kind::Normal),
        ] {
            let mut ws = full_design();
            find(&mut ws, "orch-mergeq").deps.push(dep(to, kind));
            caught(&ws, Rule::Prohibition(3));
        }
    }

    #[test]
    fn rule_4_adapters_use_neither_engine_nor_store() {
        for (from, to, kind) in [
            ("orch-adapter-codex", "orch-engine", Kind::Normal),
            ("orch-adapter-claude", "orch-store", Kind::Dev),
            ("orch-adapter-agy", "orch-engine", Kind::Normal),
        ] {
            let mut ws = full_design();
            find(&mut ws, from).deps.push(dep(to, kind));
            caught(&ws, Rule::Prohibition(4));
        }
    }

    #[test]
    fn rule_5_engine_does_not_use_the_tui() {
        let mut ws = full_design();
        find(&mut ws, "orch-engine")
            .deps
            .push(dep("orch-tui", Kind::Dev));
        caught(&ws, Rule::Prohibition(5));
    }

    #[test]
    fn reads_cargo_metadata() {
        let json = br#"{
          "workspace_members": ["path+file:///w/crates/orch-mergeq#0.0.1",
                                "path+file:///w/crates/orch-engine#0.0.1"],
          "packages": [
            {"id": "path+file:///w/crates/orch-mergeq#0.0.1", "name": "orch-mergeq",
             "dependencies": [], "features": {}},
            {"id": "path+file:///w/crates/orch-engine#0.0.1", "name": "orch-engine",
             "dependencies": [
               {"name": "orch-mergeq", "kind": null, "optional": false, "features": [],
                "path": "/w/crates/orch-mergeq"},
               {"name": "orch-mergeq", "kind": "dev", "optional": false, "features": [],
                "path": "/w/crates/orch-mergeq", "rename": "mq"},
               {"name": "serde_json", "kind": "build", "optional": true, "features": ["std"],
                "source": "registry+https://github.com/rust-lang/crates.io-index"},
               {"name": "orch-store", "kind": null, "optional": false, "features": [],
                "source": "git+https://example.invalid/orch?rev=0#0"}],
             "features": {"default": ["x"], "x": []}}
          ]
        }"#;
        let ws = parse_metadata(json).unwrap();
        assert_eq!(ws.crates.len(), 2);
        let e = &ws.crates[1];
        assert_eq!(e.name, "orch-engine");
        assert_eq!(e.deps.len(), 4);
        assert!(e.deps[0].internal && e.deps[0].local && e.deps[0].kind == Kind::Normal);
        assert!(e.deps[1].internal && e.deps[1].kind == Kind::Dev);
        assert_eq!((e.deps[0].key(), e.deps[1].key()), ("orch-mergeq", "mq"));
        let s = &e.deps[2];
        assert!(!s.internal && s.kind == Kind::Build && s.optional && s.features == ["std"]);
        // An orch crate from git is still an orch crate (not a workspace member here, but named
        // like one), and it is not local.
        let g = &e.deps[3];
        assert!(g.internal && !g.local);
        assert_eq!(e.features["default"], ["x"]);
        assert_eq!(rules(&ws), vec![Rule::NotLocal]);
    }

    #[test]
    fn an_orch_crate_from_git_or_a_registry_fails() {
        // Before, a non-path orch dependency counted as external and skipped the graph and
        // rule 1: orch-tui could take orch-engine from git.
        let mut ws = full_design();
        let mut d = dep("orch-engine", Kind::Normal);
        d.local = false;
        find(&mut ws, "orch-tui").deps.push(d);
        let found = rules(&ws);
        for r in [Rule::NotLocal, Rule::Graph, Rule::Prohibition(1)] {
            assert!(found.contains(&r), "{r}: {:?}", check(&ws));
        }
        // An allowed edge taken from git fails on its source alone.
        let mut ws = full_design();
        let c = find(&mut ws, "orch-tui");
        let i = c.deps.iter().position(|d| d.name == "orch-client").unwrap();
        c.deps[i].local = false;
        assert_eq!(rules(&ws), vec![Rule::NotLocal]);
    }
}
